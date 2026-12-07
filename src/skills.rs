//! Small native registry for skills: per-project and global
//! library skills, stored privately under `data/skills/<scope>/registry.json`.

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::state;

/// Imported markdown is bounded so a large file cannot flood the registry.
const MAX_IMPORT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Skill {
    pub id: String,
    pub name: String,
    pub description: String,
    pub body: String,
    pub roles: Vec<String>,
    pub enabled: bool,
}

pub struct SkillStore {
    path: PathBuf,
    skills: Vec<Skill>,
}

/// Normalize a name into a consistent slug: lowercase, non-alphanumeric runs
/// collapse to a single `-`, no leading or trailing `-`.
pub fn slug(name: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in name.trim().to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            if dash && !out.is_empty() {
                out.push('-');
            }
            dash = false;
            out.push(c);
        } else {
            dash = true;
        }
    }
    out
}

impl SkillStore {
    /// `project` selects a per-project registry; `None` opens the global one.
    pub fn open(data: &Path, project: Option<&str>) -> Result<Self> {
        let scope = match project {
            Some(project) => {
                let s = slug(project);
                ensure!(!s.is_empty(), "project name must contain letters or digits");
                s
            }
            None => "global".to_string(),
        };
        let dir = data.join("skills").join(scope);
        state::private_dir(&dir)?;
        let path = dir.join("registry.json");
        let skills = if path.exists() {
            state::read(&path)?
        } else {
            Vec::new()
        };
        Ok(Self { path, skills })
    }

    pub fn list(&self) -> &[Skill] {
        &self.skills
    }

    /// Selector: exact id, slug of id, or case-insensitive name.
    pub fn get(&self, selector: &str) -> Option<&Skill> {
        self.skills.iter().find(|s| {
            s.id == selector
                || s.id == slug(selector)
                || s.name.eq_ignore_ascii_case(selector.trim())
        })
    }

    pub fn create(
        &mut self,
        name: &str,
        description: &str,
        body: &str,
        roles: Vec<String>,
    ) -> Result<Skill> {
        ensure!(!name.trim().is_empty(), "skill name is empty");
        let skill = Skill {
            id: String::new(),
            name: name.trim().to_string(),
            description: description.trim().to_string(),
            body: body.to_string(),
            roles,
            enabled: true,
        };
        self.insert(skill)
    }

    pub fn update(&mut self, skill: Skill) -> Result<()> {
        ensure!(!skill.name.trim().is_empty(), "skill name is empty");
        ensure!(
            slug(&skill.name) == slug(&skill.id),
            "id must match the skill name"
        );
        let slot = self
            .skills
            .iter_mut()
            .find(|s| s.id == skill.id)
            .with_context(|| format!("unknown skill {}", skill.id))?;
        *slot = skill;
        self.save()
    }

    pub fn remove(&mut self, id: &str) -> Result<Skill> {
        let index = self
            .skills
            .iter()
            .position(|s| s.id == id)
            .with_context(|| format!("unknown skill {id}"))?;
        let skill = self.skills.remove(index);
        self.save()?;
        Ok(skill)
    }

    /// Parse a markdown file with optional `---` frontmatter (`name`,
    /// `description`, `roles` as a comma-separated list). Content is stored
    /// as inert text; it is never executed.
    pub fn import_markdown(&mut self, path: &Path) -> Result<Skill> {
        let file = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
        let mut raw = String::new();
        file.take(MAX_IMPORT_BYTES as u64 + 1)
            .read_to_string(&mut raw)
            .with_context(|| format!("read {}", path.display()))?;
        ensure!(
            raw.len() <= MAX_IMPORT_BYTES,
            "markdown import exceeds {MAX_IMPORT_BYTES} bytes"
        );
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("skill");
        let mut name = stem.to_string();
        let mut description = String::new();
        let mut roles = Vec::new();
        let rest = match raw
            .strip_prefix("---\n")
            .or_else(|| raw.strip_prefix("---\r\n"))
        {
            Some(rest) => match rest.split_once("\n---") {
                Some((front, rest)) => {
                    for line in front.lines() {
                        let Some((key, value)) = line.split_once(':') else {
                            continue;
                        };
                        let value = value.trim();
                        match key.trim().to_ascii_lowercase().as_str() {
                            "name" if !value.is_empty() => name = value.to_string(),
                            "description" => description = value.to_string(),
                            "roles" => {
                                roles = value
                                    .split(',')
                                    .map(|r| r.trim().to_string())
                                    .filter(|r| !r.is_empty())
                                    .collect()
                            }
                            _ => {}
                        }
                    }
                    rest.trim_start_matches('\n').trim_start()
                }
                None => raw.trim_start_matches("---").trim_start(),
            },
            None => raw.trim_start(),
        };
        self.create(&name, &description, rest, roles)
    }

    /// Copy another skill into this registry (project-local mirror of a
    /// global library skill), keeping the original id.
    pub fn link(&mut self, skill: &Skill) -> Result<Skill> {
        ensure!(
            !slug(&skill.name).is_empty() && !skill.id.is_empty(),
            "linked skill has an invalid name or id"
        );
        ensure!(
            self.get(&skill.id).is_none(),
            "skill {} is already linked",
            skill.id
        );
        let copy = skill.clone();
        self.skills.push(copy.clone());
        self.save()?;
        Ok(copy)
    }

    pub fn instructions(&self, role: &str, byte_limit: usize) -> Result<String> {
        let mut instructions = String::new();
        for skill in self.skills.iter().filter(|skill| {
            skill.enabled && (skill.roles.is_empty() || skill.roles.iter().any(|name| name == role))
        }) {
            let section = format!("\n\nSkill {}:\n{}", skill.name, skill.body);
            ensure!(
                instructions.len() + section.len() <= byte_limit,
                "active skills exceed {byte_limit} bytes for role {role}"
            );
            instructions.push_str(&section);
        }
        Ok(instructions)
    }

    /// Assign a unique id from the normalized name, then persist.
    fn insert(&mut self, mut skill: Skill) -> Result<Skill> {
        let base = slug(&skill.name);
        ensure!(
            !base.is_empty(),
            "skill name must contain letters or digits"
        );
        let mut id = base.clone();
        for n in 2u32.. {
            if self.skills.iter().any(|s| s.id == id) {
                id = format!("{base}-{n}");
            } else {
                break;
            }
        }
        skill.id = id;
        self.skills.push(skill.clone());
        self.save()?;
        Ok(skill)
    }

    fn save(&self) -> Result<()> {
        state::write(&self.path, &self.skills, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, SkillStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = SkillStore::open(dir.path(), Some("Proj One")).unwrap();
        (dir, store)
    }

    #[test]
    fn slug_normalizes_consistently() {
        assert_eq!(slug("Rust  Style!"), "rust-style");
        assert_eq!(slug("  --API-- Docs--  "), "api-docs");
        assert_eq!(slug("!!!"), "");
    }

    #[test]
    fn crud_and_persistence_roundtrip() {
        let (dir, mut store) = store();
        let skill = store
            .create(
                "Release Notes",
                "Draft release notes",
                "body one",
                vec!["writer".into()],
            )
            .unwrap();
        assert_eq!(skill.id, "release-notes");
        assert_eq!(store.list().len(), 1);
        assert!(store.get("release-notes").is_some());
        assert!(store.get("RELEASE NOTES").is_some());
        store.create("release notes", "", "", vec![]).unwrap();
        assert_eq!(store.get("release-notes-2").unwrap().id, "release-notes-2");
        let mut updated = store.get("release-notes").unwrap().clone();
        updated.description = "updated".into();
        updated.enabled = false;
        store.update(updated).unwrap();
        assert!(!store.get("release-notes").unwrap().enabled);
        store.remove("release-notes").unwrap();
        assert!(store.get("release-notes-2").is_some());
        drop(store);
        let reopened = SkillStore::open(dir.path(), Some("Proj One")).unwrap();
        assert_eq!(reopened.list().len(), 1);
        // Project scope is isolated from the global library.
        let global = SkillStore::open(dir.path(), None).unwrap();
        assert!(global.list().is_empty());
    }

    #[test]
    fn create_rejects_invalid_names() {
        let (_dir, mut store) = store();
        assert!(store.create("  ", "d", "b", vec![]).is_err());
        assert!(store.create("!!!", "d", "b", vec![]).is_err());
    }

    #[test]
    fn import_markdown_parses_frontmatter_without_executing() {
        let (dir, mut store) = store();
        let md = dir.path().join("Triage Runbook.md");
        std::fs::write(
            &md,
            "---\nname: triage-runbook\ndescription: How to triage\nroles: oncall, sre\n---\nRun the checks.\n",
        )
        .unwrap();
        let skill = store.import_markdown(&md).unwrap();
        assert_eq!(skill.name, "triage-runbook");
        assert_eq!(skill.id, "triage-runbook");
        assert_eq!(skill.description, "How to triage");
        assert_eq!(skill.roles, vec!["oncall".to_string(), "sre".to_string()]);
        assert_eq!(skill.body, "Run the checks.\n");
        // Plain markdown without frontmatter falls back to the file stem.
        let plain = dir.path().join("plain.md");
        std::fs::write(&plain, "# Plain\nBody text\n").unwrap();
        let skill = store.import_markdown(&plain).unwrap();
        assert_eq!(skill.name, "plain");
        assert!(skill.roles.is_empty());
    }

    #[test]
    fn link_copies_skill_between_stores() {
        let (dir, _global) = store();
        let mut global = SkillStore::open(dir.path(), None).unwrap();
        let skill = global
            .create("Shared", "shared desc", "body", vec![])
            .unwrap();
        let mut project = SkillStore::open(dir.path(), Some("Proj One")).unwrap();
        let copy = project.link(&skill).unwrap();
        assert_eq!(copy.name, skill.name);
        assert_eq!(copy.id, skill.id);
        assert!(project.link(&skill).is_err());
    }

    #[test]
    fn active_skills_are_role_scoped_and_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = SkillStore::open(dir.path(), None).unwrap();
        store.create("Shared", "", "common", Vec::new()).unwrap();
        store
            .create("Reviewer", "", "review this", vec!["reviewer".into()])
            .unwrap();
        assert!(
            !store
                .instructions("assistant", 100)
                .unwrap()
                .contains("review this")
        );
        assert!(
            store
                .instructions("reviewer", 100)
                .unwrap()
                .contains("review this")
        );
        assert!(store.instructions("assistant", 5).is_err());
    }
}
