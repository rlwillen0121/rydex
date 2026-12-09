//! Registration store for project checkouts.
//!
//! Each registered project gets one private directory under `<data_dir>/projects`
//! holding a single `record.json`. Records are written atomically (unique temp
//! file, `fsync`, then rename), are owner-only, and are keyed by a deterministic
//! id derived from SHA256 of the canonical project path, so re-registering the
//! same checkout from any process is idempotent and the registration is stable.
//! Removing a registration deletes only the record directory; the project
//! checkout on disk is never touched.

use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::state;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const RECORD_FILE: &str = "record.json";

#[path = "projects/import.rs"]
pub mod import;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub path: PathBuf,
    #[serde(default)]
    pub settings: ProjectSettings,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectSettings {
    pub kind: Kind,
    pub client: Option<String>,
    pub brief: Option<String>,
    pub connection: Option<String>,
    pub max_auto_continues: Option<usize>,
    pub max_depth: Option<u8>,
    pub max_concurrent: Option<usize>,
    pub max_budget_usd: Option<f64>,
    pub auto_continue: Option<bool>,
    pub run_messaging: Option<bool>,
    pub staffing_goal: StaffingGoal,
    #[serde(default)]
    pub staffing_mode: StaffingMode,
    #[serde(default)]
    pub review_policy: ReviewPolicy,
}

/// Whether the runtime may adjust role effort for each assignment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum StaffingMode {
    #[default]
    Auto,
    Fixed,
}

/// When completed worker output should receive an additional review.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum ReviewPolicy {
    #[default]
    Risk,
    Always,
    Never,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum StaffingGoal {
    #[default]
    Balanced,
    Speed,
    Cost,
}

impl StaffingGoal {
    pub fn guidance(self) -> &'static str {
        match self {
            Self::Balanced => "",
            Self::Speed => {
                "\nStart independent reports early when they shorten the task. Keep critical-path work moving while reports run."
            }
            Self::Cost => {
                "\nHandle small steps directly and avoid duplicate investigation. Assign reports when the work needs a distinct role or a separate verification."
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    #[default]
    Code,
    Engagement,
}

pub struct ProjectStore {
    root: PathBuf,
}

impl ProjectStore {
    pub fn open(data_dir: &Path) -> Result<Self> {
        let root = data_dir.join("projects");
        state::private_dir(&root)?;
        Ok(Self { root })
    }

    pub fn list(&self) -> Result<Vec<Project>> {
        let entries =
            fs::read_dir(&self.root).with_context(|| format!("read {}", self.root.display()))?;
        let mut projects = Vec::new();
        for entry in entries {
            let entry = entry.context("iterate project records")?;
            if !entry.file_type().context("inspect record entry")?.is_dir() {
                continue;
            }
            let record_path = entry.path().join(RECORD_FILE);
            if record_path.exists() {
                projects.push(read_record(&record_path)?);
            }
        }
        projects.sort_by(|a, b| (&a.name, &a.path).cmp(&(&b.name, &b.path)));
        Ok(projects)
    }

    pub fn add(&self, path: &Path, name: Option<&str>) -> Result<Project> {
        let canonical = path
            .canonicalize()
            .with_context(|| format!("canonicalize project path {}", path.display()))?;
        ensure!(
            canonical.is_dir(),
            "{} is not a directory",
            canonical.display()
        );
        let name = clean_name(
            name.map(str::to_owned)
                .or_else(|| {
                    canonical
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                })
                .unwrap_or_default(),
        )?;
        let id = project_id(&canonical);
        let dir = self.root.join(&id);
        let record_path = dir.join(RECORD_FILE);
        if record_path.exists() {
            // Duplicate registration: return the existing record unchanged.
            return read_record(&record_path);
        }
        let project = Project {
            id,
            name,
            path: canonical,
            settings: ProjectSettings::default(),
        };
        state::private_dir(&dir)?;
        match state::write(&record_path, &project, true) {
            Ok(()) => Ok(project),
            Err(_) if record_path.is_file() => read_record(&record_path),
            Err(error) => Err(error),
        }
    }

    pub fn find(&self, selector: Option<&str>, cwd: &Path) -> Result<Option<Project>> {
        let projects = self.list()?;
        match selector {
            Some(selector) => {
                let selector = selector.trim();
                ensure!(!selector.is_empty(), "project selector is empty");
                let canonical_selector = Path::new(selector)
                    .canonicalize()
                    .ok()
                    .filter(|path| path.is_dir());
                let matches: Vec<&Project> = projects
                    .iter()
                    .filter(|project| {
                        project.id == selector
                            || project.name == selector
                            || canonical_selector
                                .as_ref()
                                .is_some_and(|path| *path == project.path)
                    })
                    .collect();
                match matches.len() {
                    0 => Ok(None),
                    1 => Ok(Some(matches[0].clone())),
                    _ => {
                        let names: Vec<&str> = matches.iter().map(|p| p.name.as_str()).collect();
                        bail!("ambiguous project selector {selector:?}: matches {names:?}")
                    }
                }
            }
            None => {
                let cwd = cwd
                    .canonicalize()
                    .with_context(|| format!("canonicalize {}", cwd.display()))?;
                let best = projects
                    .iter()
                    .filter(|project| cwd.starts_with(&project.path))
                    .max_by_key(|project| {
                        (
                            project.path.components().count(),
                            project.path.as_os_str().len(),
                        )
                    });
                Ok(best.cloned())
            }
        }
    }

    pub fn save(&self, mut project: Project, name: Option<String>) -> Result<Project> {
        ensure!(
            project.id == project_id(&project.path),
            "invalid project record"
        );
        if let Some(name) = name {
            project.name = clean_name(name)?;
        }
        state::write(
            &self.root.join(&project.id).join(RECORD_FILE),
            &project,
            false,
        )?;
        Ok(project)
    }

    pub fn remove(&self, id: &str) -> Result<Project> {
        ensure!(
            id.len() == 64 && id.chars().all(|c| c.is_ascii_hexdigit()),
            "invalid project id {id:?}"
        );
        let dir = self.root.join(id);
        let record_path = dir.join(RECORD_FILE);
        let project = read_record(&record_path)
            .with_context(|| format!("no registered project with id {id:?}"))?;
        ensure!(
            fs::symlink_metadata(&dir)?.is_dir(),
            "expected a real project record directory"
        );
        fs::remove_file(&record_path)?;
        let _ = fs::remove_dir(&dir);
        Ok(project)
    }
}

/// A non-persisted project context for a folder that was never registered.
/// It uses the same deterministic id a registration would receive and the
/// default settings, and it writes nothing: sessions in any folder can use
/// built-in helpers without `init`.
pub fn unregistered(path: &Path) -> Result<Project> {
    let canonical = path
        .canonicalize()
        .with_context(|| format!("canonicalize workspace {}", path.display()))?;
    ensure!(
        canonical.is_dir(),
        "{} is not a directory",
        canonical.display()
    );
    let name = canonical
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "workspace".to_owned());
    Ok(Project {
        id: project_id(&canonical),
        name,
        path: canonical,
        settings: ProjectSettings::default(),
    })
}

fn clean_name(name: String) -> Result<String> {
    let name = name.trim();
    ensure!(!name.is_empty(), "project name is empty");
    ensure!(
        name.chars().all(|c| !c.is_control() && c != '/'),
        "project name contains invalid characters"
    );
    Ok(name.to_owned())
}

fn project_id(canonical_path: &Path) -> String {
    format!(
        "{:x}",
        Sha256::digest(canonical_path.as_os_str().as_bytes())
    )
}

fn read_record(record_path: &Path) -> Result<Project> {
    let project: Project = state::read(record_path)?;
    ensure!(
        record_path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == project.id.as_str()),
        "project id disagrees with its directory",
    );
    Ok(project)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unregistered_context_matches_registration_id_and_writes_nothing() -> Result<()> {
        let tmp = tempfile::TempDir::new()?;
        let folder = tmp.path().join("loose");
        fs::create_dir(&folder)?;
        let state = tmp.path().join("state");
        let store = ProjectStore::open(&state)?;
        let virtual_project = unregistered(&folder)?;
        assert_eq!(virtual_project.path, folder.canonicalize()?);
        assert_eq!(virtual_project.settings, ProjectSettings::default());
        assert!(store.list()?.is_empty(), "no record may be written");
        assert_eq!(store.add(&folder, None)?.id, virtual_project.id);
        Ok(())
    }

    #[test]
    fn nested_selection_idempotence_and_removal() -> Result<()> {
        let tmp = tempfile::TempDir::new()?;
        let store = ProjectStore::open(&tmp.path().join("state"))?;

        let repo = tmp.path().join("repo");
        let nested = repo.join("crates").join("inner");
        fs::create_dir_all(&nested)?;

        // First registration derives the name from the directory.
        let alpha = store.add(&repo, None)?;
        assert_eq!(alpha.name, "repo");
        assert_eq!(alpha.path, repo.canonicalize()?);

        // Duplicate adds (with and without an explicit name) return the existing record.
        let alpha_again = store.add(&repo, Some("alpha"))?;
        assert_eq!(alpha_again, alpha);
        assert_eq!(store.list()?, vec![alpha.clone()]);

        // A nested checkout gets a distinct, deterministic id.
        let inner = store.add(&nested, None)?;
        assert_ne!(inner.id, alpha.id);
        assert_eq!(inner, store.add(&nested, None)?);

        // Without a selector, the longest canonical ancestor wins.
        assert_eq!(store.find(None, &nested)?, Some(inner.clone()));
        assert_eq!(store.find(None, &repo)?, Some(alpha.clone()));
        // Unrelated directories match nothing.
        assert_eq!(store.find(None, tmp.path())?, None);

        // Exact lookup by id, name, and path.
        assert_eq!(store.find(Some(&inner.id), &repo)?, Some(inner.clone()));
        assert_eq!(store.find(Some("inner"), &repo)?, Some(inner.clone()));
        assert_eq!(
            store.find(Some(&nested.display().to_string()), &repo)?,
            Some(inner.clone())
        );

        // Empty names are rejected.
        assert!(store.add(&repo, Some("   ")).is_err());
        // Duplicate names are rejected as ambiguous when used as a selector.
        fs::create_dir_all(tmp.path().join("other"))?;
        let twin = store.add(&tmp.path().join("other"), Some("inner"))?;
        assert!(
            store.find(Some("inner"), &repo).is_err(),
            "ambiguous name must be rejected"
        );

        // Removing a registration only deletes the record; the checkout is intact.
        store.remove(&twin.id)?;
        assert!(tmp.path().join("other").is_dir());
        assert!(store.remove(&twin.id).is_err(), "removed id is gone");
        assert_eq!(store.list()?, vec![inner.clone(), alpha.clone()]);

        // Removing the nested registration keeps the nested checkout on disk,
        // and selection then falls back to the longest remaining ancestor.
        store.remove(&inner.id)?;
        assert!(nested.is_dir());
        assert_eq!(store.find(None, &nested)?, Some(alpha.clone()));
        assert_eq!(store.find(None, &repo)?, Some(alpha.clone()));
        assert_eq!(store.list()?, vec![alpha]);
        Ok(())
    }
}
