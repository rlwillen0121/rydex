use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::state;

/// A single position in the team org chart.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Role {
    pub slug: String,
    pub name: String,
    pub reports_to: Option<String>,
    pub instructions: String,
    pub connection: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub read_only: bool,
}

impl Role {
    fn root(slug: &str, name: &str) -> Self {
        Self {
            slug: slug.to_string(),
            name: name.to_string(),
            reports_to: None,
            instructions: String::new(),
            connection: None,
            model: None,
            effort: None,
            read_only: false,
        }
    }
}

/// The full org chart for one project.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Team {
    pub roles: Vec<Role>,
}

fn valid_slug(slug: &str) -> bool {
    let bytes = slug.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
}

fn valid_project_id(project_id: &str) -> bool {
    project_id.len() == 64 && project_id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn validate_slug(slug: &str) -> Result<()> {
    ensure!(valid_slug(slug), "invalid slug: {slug:?}");
    Ok(())
}

fn team_path(data: &Path, project_id: &str) -> Result<std::path::PathBuf> {
    ensure!(
        valid_project_id(project_id),
        "project id must be 64 hex characters"
    );
    let dir = data.join("teams");
    state::private_dir(&dir)?;
    Ok(dir.join(format!("{project_id}.json")))
}

fn template_path(data: &Path, slug: &str) -> Result<std::path::PathBuf> {
    validate_slug(slug)?;
    let dir = data.join("templates");
    state::private_dir(&dir)?;
    Ok(dir.join(format!("{slug}.json")))
}

/// Loads the team for a project, or returns the default single-root team.
pub fn load(data: &Path, project_id: &str) -> Result<Team> {
    let path = team_path(data, project_id)?;
    let team: Team = if path.exists() {
        state::read(&path)?
    } else {
        Team {
            roles: vec![Role::root("assistant", "Assistant")],
        }
    };
    team.validate()?;
    Ok(team)
}

/// Validates and persists the team for a project.
pub fn save(data: &Path, project_id: &str, team: &Team) -> Result<()> {
    team.validate()?;
    let path = team_path(data, project_id)?;
    state::write(&path, team, false)?;
    Ok(())
}

/// Lists the slugs of saved team templates, sorted.
pub fn list_templates(data: &Path) -> Result<Vec<String>> {
    let dir = data.join("templates");
    let mut slugs = Vec::new();
    if dir.exists() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "json")
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            {
                slugs.push(stem.to_string());
            }
        }
    }
    slugs.sort();
    Ok(slugs)
}

/// Loads a team template previously saved under `slug`.
pub fn load_template(data: &Path, slug: &str) -> Result<Team> {
    let path = template_path(data, slug)?;
    let team: Team = state::read(&path)?;
    team.validate()?;
    Ok(team)
}

/// Validates and saves a team as a named template.
pub fn save_template(data: &Path, slug: &str, team: &Team) -> Result<()> {
    validate_slug(slug)?;
    team.validate()?;
    let path = template_path(data, slug)?;
    state::write(&path, team, false)?;
    Ok(())
}

/// Removes a saved template by slug.
pub fn remove_template(data: &Path, slug: &str) -> Result<()> {
    let path = template_path(data, slug)?;
    ensure!(path.exists(), "template {slug:?} not found");
    std::fs::remove_file(&path)?;
    Ok(())
}

impl Team {
    fn get(&self, slug: &str) -> Option<&Role> {
        self.roles.iter().find(|role| role.slug == slug)
    }

    /// Returns the role with the given slug.
    pub fn find(&self, role: &str) -> Result<&Role> {
        self.get(role)
            .ok_or_else(|| anyhow::anyhow!("role {role:?} not found"))
    }

    /// Inserts or replaces one role, preserving every other role.
    pub fn set(&mut self, role: Role) -> Result<()> {
        validate_slug(&role.slug)?;
        ensure!(!role.name.trim().is_empty(), "role name is empty");
        let mut roles: Vec<Role> = self
            .roles
            .iter()
            .filter(|r| r.slug != role.slug)
            .cloned()
            .collect();
        roles.push(role);
        let candidate = Team { roles };
        candidate.validate()?;
        self.roles = candidate.roles;
        Ok(())
    }

    /// Removes a role. Direct children are reparented to `reparent` when
    /// given; removal fails if children exist and no target is supplied.
    pub fn remove(&mut self, slug: &str, reparent: Option<&str>) -> Result<()> {
        ensure!(self.get(slug).is_some(), "role {slug:?} not found");
        let children: Vec<String> = self
            .roles
            .iter()
            .filter(|r| r.reports_to.as_deref() == Some(slug))
            .map(|r| r.slug.clone())
            .collect();
        match reparent {
            None => {
                ensure!(
                    children.is_empty(),
                    "role {slug:?} has children {children:?}; specify a reparent target"
                );
            }
            Some(target) => {
                ensure!(target != slug, "cannot reparent onto the removed role");
                ensure!(
                    self.get(target).is_some(),
                    "reparent target {target:?} not found"
                );
            }
        }
        self.roles.retain(|r| r.slug != slug);
        if let Some(target) = reparent {
            for child in &mut self.roles {
                if child.reports_to.as_deref() == Some(slug) {
                    child.reports_to = Some(target.to_string());
                }
            }
        }
        self.validate()?;
        Ok(())
    }

    /// Checks slug uniqueness, a single root, existing parents, and acyclicity.
    pub fn validate(&self) -> Result<()> {
        let mut seen = HashSet::new();
        let mut roots = 0;
        for role in &self.roles {
            ensure!(
                seen.insert(role.slug.as_str()),
                "duplicate slug {:?}",
                role.slug
            );
            ensure!(valid_slug(&role.slug), "invalid slug {:?}", role.slug);
            ensure!(
                !role.name.trim().is_empty(),
                "role {:?} has an empty name",
                role.slug
            );
            if role.reports_to.is_none() {
                roots += 1;
            }
        }
        ensure!(roots == 1, "team must have exactly one root, found {roots}");
        for role in &self.roles {
            if let Some(parent) = &role.reports_to {
                ensure!(
                    self.get(parent).is_some(),
                    "role {:?} reports to unknown role {parent:?}",
                    role.slug
                );
            }
            let mut walker = role;
            let mut visited = HashSet::new();
            while let Some(parent) = &walker.reports_to {
                ensure!(
                    visited.insert(parent.as_str()),
                    "cycle detected at role {:?}",
                    role.slug
                );
                walker = self
                    .get(parent)
                    .with_context(|| format!("unknown parent {parent:?}"))?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chart() -> Team {
        Team {
            roles: vec![
                Role::root("chief", "Chief"),
                Role::root_child("eng", "Eng", "chief"),
                Role::root_child("qa", "QA", "eng"),
            ],
        }
    }

    impl Role {
        fn root_child(slug: &str, name: &str, parent: &str) -> Self {
            Self {
                reports_to: Some(parent.to_string()),
                ..Role::root(slug, name)
            }
        }
    }

    #[test]
    fn validate_accepts_single_root() {
        chart().validate().unwrap();
    }

    #[test]
    fn validate_rejects_missing_parent_and_bad_roots() {
        let mut team = chart();
        team.roles[1].reports_to = Some("ghost".into());
        assert!(team.validate().is_err());
        team.roles[1].reports_to = None;
        assert!(team.validate().is_err()); // two roots now
    }

    #[test]
    fn validate_rejects_cycles_and_duplicates() {
        let mut team = chart();
        team.roles[0].reports_to = Some("qa".into()); // chief -> qa -> eng -> chief
        assert!(team.validate().is_err());
        team = chart();
        team.roles.push(team.roles[0].clone());
        assert!(team.validate().is_err());
    }

    #[test]
    fn set_preserves_other_roles() {
        let mut team = chart();
        team.set(Role {
            name: "Eng Lead".into(),
            ..Role::root_child("eng", "Eng", "chief")
        })
        .unwrap();
        assert_eq!(team.find("eng").unwrap().name, "Eng Lead");
        assert_eq!(team.find("qa").unwrap().reports_to.as_deref(), Some("eng"));
    }

    #[test]
    fn remove_reparents_children() {
        let mut team = chart();
        team.remove("eng", Some("chief")).unwrap();
        assert_eq!(
            team.find("qa").unwrap().reports_to.as_deref(),
            Some("chief")
        );
        team.validate().unwrap();
        let mut team = chart();
        assert!(team.remove("eng", None).is_err());
    }

    #[test]
    fn save_load_roundtrip_and_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let id = "f".repeat(64);
        let team = chart();
        save(dir.path(), &id, &team).unwrap();
        assert_eq!(load(dir.path(), &id).unwrap(), team);
        let other = "b".repeat(64);
        let default = load(dir.path(), &other).unwrap();
        assert_eq!(default.roles, vec![Role::root("assistant", "Assistant")]);
    }
}
