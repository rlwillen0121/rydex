//! Managed git worktrees for harness tasks.
//!
//! Every managed worktree lives at `<data_dir>-worktrees/<project-hash>/<slug>`
//! (a sibling of the state directory, see [`root`]) on branch
//! `harness/<project-hash>/<slug>`, created from the repository HEAD.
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

/// Read-only status for a changed worker branch relative to the current
/// repository HEAD.
#[derive(Debug, Clone, Serialize)]
pub struct Preflight {
    pub target_head: String,
    pub branch: String,
    pub path: PathBuf,
    pub ahead_commits: u64,
    pub behind_commits: u64,
    pub has_uncommitted_changes: bool,
    pub can_fast_forward: bool,
}

/// Read-only review material for one managed branch. Untracked contents are
/// intentionally not read; the result names them so the reviewer can inspect
/// the isolated worktree directly.
#[derive(Debug, Clone, Serialize)]
pub struct BranchReview {
    pub selector: String,
    pub branch: String,
    pub path: PathBuf,
    pub target_head: String,
    pub branch_head: String,
    pub merge_base: String,
    pub ahead_commits: u64,
    pub behind_commits: u64,
    pub has_uncommitted_changes: bool,
    pub can_fast_forward: bool,
    pub needs_review: bool,
    pub risk_reasons: Vec<String>,
    pub commits: String,
    pub patch: String,
    pub untracked_files: Vec<String>,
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

/// A stable, safe branch prefix for all worker worktrees belonging to a run.
pub fn run_scope_prefix(run_id: &str) -> String {
    let digest = format!("{:x}", Sha256::digest(run_id.as_bytes()));
    format!("team-{}-", &digest[..16])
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

fn has_changes(root: &Path, worktree: &Worktree, target_head: &str) -> Result<bool> {
    if !git(
        &worktree.path,
        &["status", "--porcelain", "--untracked-files=all"],
    )?
    .trim()
    .is_empty()
    {
        return Ok(true);
    }
    let branch = worktree
        .branch
        .as_deref()
        .context("managed worktree lost its branch")?;
    let ahead = git(
        root,
        &["rev-list", "--count", &format!("{target_head}..{branch}")],
    )?;
    Ok(ahead.trim() != "0")
}

pub fn list(root: &Path) -> Result<Vec<Worktree>> {
    list_parsed(&repo_root(root)?)
}

/// Lists only changed managed worktrees whose selector begins with the given
/// safe prefix. This supports run-scoped worker branches, including nested
/// workers that were created by child processes.
pub fn changed_with_prefix(root: &Path, prefix: &str) -> Result<Vec<Worktree>> {
    ensure!(
        !prefix.is_empty()
            && prefix.len() <= SLUG_MAX
            && prefix
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'),
        "invalid managed worktree prefix"
    );
    let root = repo_root(root)?;
    let branch_prefix = format!("refs/heads/harness/{}/", project_hash(&root));
    let target_head = git(&root, &["rev-parse", "HEAD"])?;
    let target_head = target_head.trim();
    let mut changed = Vec::new();
    for worktree in list_parsed(&root)? {
        let Some(branch) = worktree.branch.as_deref() else {
            continue;
        };
        let Some(selector) = branch.strip_prefix(&branch_prefix) else {
            continue;
        };
        if worktree.managed
            && selector.starts_with(prefix)
            && has_changes(&root, &worktree, target_head)?
        {
            changed.push(worktree);
        }
    }
    Ok(changed)
}

/// Classifies changed worker worktrees for one run against the current HEAD.
/// A fast-forward can still require `--snapshot` when the source is dirty.
pub fn preflight_run(root: &Path, run_id: &str) -> Result<Vec<Preflight>> {
    let prefix = run_scope_prefix(run_id);
    let root = repo_root(root)?;
    let target_head = git(&root, &["rev-parse", "HEAD"])?;
    let target_head = target_head.trim().to_string();
    let changed = changed_with_prefix(&root, &prefix)?;
    let mut out = Vec::with_capacity(changed.len());
    for worktree in changed {
        let branch = worktree
            .branch
            .clone()
            .context("managed worktree lost its branch")?;
        let ahead_commits = git(
            &root,
            &["rev-list", "--count", &format!("{target_head}..{branch}")],
        )?
        .trim()
        .parse()?;
        let behind_commits = git(
            &root,
            &["rev-list", "--count", &format!("{branch}..{target_head}")],
        )?
        .trim()
        .parse()?;
        let has_uncommitted_changes = !git(
            &worktree.path,
            &["status", "--porcelain", "--untracked-files=all"],
        )?
        .trim()
        .is_empty();
        out.push(Preflight {
            target_head: target_head.clone(),
            branch,
            path: worktree.path,
            ahead_commits,
            behind_commits,
            has_uncommitted_changes,
            can_fast_forward: behind_commits == 0,
        });
    }
    Ok(out)
}

/// The directory that holds managed worktrees for the state directory `data`.
///
/// Worktrees live beside the state directory, never inside it: confined
/// sessions protect the whole state directory from workspace tools and check
/// sandboxes, and a worker must be able to read, edit and test its own
/// checkout. Keeping them in a sibling keeps them per-installation (and
/// per-test) without punching a hole in that protection.
pub fn root(data: &Path) -> PathBuf {
    let mut name = data
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_else(|| "rydex".into());
    name.push("-worktrees");
    data.with_file_name(name)
}

pub fn create(root: &Path, data: &Path, name: &str, base: &str) -> Result<Worktree> {
    validate_selector(name)?;
    let root = repo_root(root)?;
    let dir = self::root(data).join(project_hash(&root));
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

/// Collects a bounded decision view of a managed branch without merging,
/// staging, or modifying either checkout.
pub fn review(root: &Path, selector: &str) -> Result<BranchReview> {
    let root = repo_root(root)?;
    let selector = resolve_selector(&root, selector)?.to_string();
    let worktree = find(&root, &selector)?;
    let branch = worktree
        .branch
        .clone()
        .context("managed worktree lost its branch")?;
    let target_head = git(&root, &["rev-parse", "HEAD"])?.trim().to_string();
    let branch_head = git(&root, &["rev-parse", &branch])?.trim().to_string();
    let merge_base = git(&root, &["merge-base", "HEAD", &branch])?
        .trim()
        .to_string();
    let ahead_commits = git(
        &root,
        &["rev-list", "--count", &format!("{target_head}..{branch}")],
    )?
    .trim()
    .parse()?;
    let behind_commits = git(
        &root,
        &["rev-list", "--count", &format!("{branch}..{target_head}")],
    )?
    .trim()
    .parse()?;
    let status = git(
        &worktree.path,
        &["status", "--porcelain", "--untracked-files=all"],
    )?;
    let has_uncommitted_changes = !status.trim().is_empty();
    let raw_paths = git(
        &worktree.path,
        &[
            "diff",
            "--name-only",
            "--no-renames",
            "-z",
            &merge_base,
            "--",
        ],
    )?;
    let raw_untracked = git(
        &worktree.path,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )?;
    let paths = raw_paths
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>();
    let untracked_files = raw_untracked
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>();
    let mut risk_reasons = Vec::new();
    let sensitive = paths.iter().chain(untracked_files.iter()).any(|path| {
        let path = path.to_ascii_lowercase();
        [
            "security",
            "auth",
            "credential",
            "secret",
            "crypto",
            "identity",
            "permission",
            "policy",
            "vault",
        ]
        .iter()
        .any(|needle| path.contains(needle))
    });
    if sensitive {
        risk_reasons.push("security-sensitive path changed".to_string());
    }
    let numstat = git(
        &worktree.path,
        &["diff", "--numstat", "--no-renames", &merge_base, "--"],
    )?;
    let changed_lines = numstat
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            Some(
                fields
                    .next()?
                    .parse::<u64>()
                    .ok()?
                    .saturating_add(fields.next()?.parse::<u64>().ok()?),
            )
        })
        .sum::<u64>();
    if changed_lines >= 500 {
        risk_reasons.push(format!("large tracked diff ({changed_lines} lines)"));
    }
    if !untracked_files.is_empty() {
        risk_reasons.push(format!(
            "{} untracked file(s) need direct inspection",
            untracked_files.len()
        ));
    }
    let commits = git(
        &root,
        &["log", "--oneline", &format!("{merge_base}..{branch}")],
    )?;
    let patch = diff(&root, &selector)?;
    Ok(BranchReview {
        selector,
        branch,
        path: worktree.path,
        target_head: target_head.clone(),
        branch_head,
        merge_base,
        ahead_commits,
        behind_commits,
        has_uncommitted_changes,
        can_fast_forward: behind_commits == 0,
        needs_review: !risk_reasons.is_empty(),
        risk_reasons,
        commits,
        patch,
        untracked_files,
    })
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

/// Removes a managed worktree and its branch when the worker left nothing in
/// it: no uncommitted or untracked files and no commits beyond the current
/// HEAD. Returns whether it was removed. Changed worktrees are kept for review.
pub fn remove_if_unchanged(root: &Path, selector: &str) -> Result<bool> {
    let root = repo_root(root)?;
    let selector = resolve_selector(&root, selector)?;
    let worktree = find(&root, selector)?;
    let target_head = git(&root, &["rev-parse", "HEAD"])?;
    if has_changes(&root, &worktree, target_head.trim())? {
        return Ok(false);
    }
    let path = worktree
        .path
        .to_str()
        .context("worktree path is not valid UTF-8")?;
    git(&root, &["worktree", "remove", path])?;
    // `-d` refuses a branch whose commits are not reachable from HEAD.
    git(
        &root,
        &[
            "branch",
            "-d",
            &format!("harness/{}/{selector}", project_hash(&root)),
        ],
    )?;
    Ok(true)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn git_ok(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn repository(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        git_ok(dir, &["init", "-q"]);
        git_ok(dir, &["config", "user.name", "Worktree Test"]);
        git_ok(dir, &["config", "user.email", "worktree@example.invalid"]);
        std::fs::write(dir.join("tracked.txt"), "base\n").unwrap();
        git_ok(dir, &["add", "tracked.txt"]);
        git_ok(dir, &["commit", "-qm", "base"]);
    }

    #[test]
    fn changed_prefix_finds_only_unmerged_worker_changes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let data = temp.path().join("state");
        repository(&root);

        let changed = create(
            &root,
            &data,
            "team-0123456789abcdef-0123456789abcdef-1",
            "HEAD",
        )
        .unwrap();
        let unrelated = create(&root, &data, "other-worker-1", "HEAD").unwrap();
        std::fs::write(unrelated.path.join("tracked.txt"), "unrelated edit\n").unwrap();
        assert!(
            changed_with_prefix(&root, "team-0123456789abcdef-")
                .unwrap()
                .is_empty()
        );

        std::fs::write(changed.path.join("tracked.txt"), "worker edit\n").unwrap();
        let pending = changed_with_prefix(&root, "team-0123456789abcdef-").unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].path, changed.path);

        git_ok(&changed.path, &["add", "tracked.txt"]);
        git_ok(&changed.path, &["commit", "-qm", "worker change"]);
        assert_eq!(
            changed_with_prefix(&root, "team-0123456789abcdef-")
                .unwrap()
                .len(),
            1
        );

        git_ok(
            &root,
            &["merge", "--ff-only", changed.branch.as_deref().unwrap()],
        );
        assert!(
            changed_with_prefix(&root, "team-0123456789abcdef-")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn worktrees_live_beside_the_state_directory_and_unchanged_ones_are_removed() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("repo");
        let data = base.join("state");
        repository(&root);
        assert_eq!(super::root(&data), base.join("state-worktrees"));

        let clean = create(&root, &data, "helper-clean-1", "HEAD").unwrap();
        assert!(clean.path.starts_with(base.join("state-worktrees")));
        assert!(!clean.path.starts_with(&data));
        let dirty = create(&root, &data, "helper-dirty-1", "HEAD").unwrap();
        std::fs::write(dirty.path.join("new.txt"), "work\n").unwrap();

        assert!(remove_if_unchanged(&root, "helper-clean-1").unwrap());
        assert!(!clean.path.exists());
        assert!(
            git(&root, &["branch", "--list", "harness/*/helper-clean-1"])
                .unwrap()
                .trim()
                .is_empty()
        );
        assert!(!remove_if_unchanged(&root, "helper-dirty-1").unwrap());
        assert!(dirty.path.join("new.txt").exists());
    }

    #[test]
    fn changed_prefix_rejects_unsafe_selectors() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        repository(&root);
        assert!(changed_with_prefix(&root, "../outside").is_err());
    }

    #[test]
    fn run_preflight_marks_stale_worker_branches_as_not_fast_forwardable() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let data = temp.path().join("state");
        repository(&root);

        let run_id = "r-test-run";
        let selector = format!("{}0123456789abcdef-2", run_scope_prefix(run_id));
        let worker = create(&root, &data, &selector, "HEAD").unwrap();
        std::fs::write(worker.path.join("new.txt"), "worker change\n").unwrap();

        std::fs::write(root.join("tracked.txt"), "root change\n").unwrap();
        git_ok(&root, &["add", "tracked.txt"]);
        git_ok(&root, &["commit", "-qm", "advance target"]);

        let rows = preflight_run(&root, run_id).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].branch, worker.branch.unwrap());
        assert_eq!(rows[0].behind_commits, 1);
        assert_eq!(rows[0].ahead_commits, 0);
        assert!(rows[0].has_uncommitted_changes);
        assert!(!rows[0].can_fast_forward);
    }

    #[test]
    fn branch_review_is_read_only_and_flags_sensitive_untracked_work() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let data = temp.path().join("state");
        repository(&root);
        let target_head = git(&root, &["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string();
        let worker = create(&root, &data, "review-branch", "HEAD").unwrap();
        std::fs::write(worker.path.join("tracked.txt"), "reviewed content\n").unwrap();
        std::fs::write(worker.path.join("auth-config.txt"), "untracked content\n").unwrap();

        let review = review(&root, "review-branch").unwrap();
        assert_eq!(review.selector, "review-branch");
        assert_eq!(review.target_head, target_head);
        assert!(review.has_uncommitted_changes);
        assert!(review.can_fast_forward);
        assert!(review.needs_review);
        assert!(
            review
                .risk_reasons
                .iter()
                .any(|reason| reason.contains("security-sensitive"))
        );
        assert!(review.patch.contains("reviewed content"));
        assert_eq!(review.untracked_files, vec!["auth-config.txt"]);
        assert_eq!(
            git(&root, &["rev-parse", "HEAD"]).unwrap().trim(),
            target_head
        );
        assert!(worker.path.join("tracked.txt").exists());
    }
}
