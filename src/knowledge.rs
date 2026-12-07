use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::state;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Knowledge {
    pub items: Vec<Item>,
    pub edges: Vec<Edge>,
    pub notes: Vec<Note>,
    pub plan: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub summary: String,
    pub aliases: Vec<String>,
    pub facts: Vec<String>,
    pub retired: bool,
    pub updated_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Edge {
    pub id: String,
    pub from: String,
    pub to: String,
    pub relation: String,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Note {
    pub id: String,
    pub title: String,
    pub text: String,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// Stable hex id from NUL-separated parts, so upserts never churn ids.
fn digest(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update(part.as_bytes());
        hash.update([0]);
    }
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn norm(name: &str) -> String {
    name.trim().to_lowercase()
}

pub struct Store {
    path: PathBuf,
    pub data: Knowledge,
}

impl Store {
    /// Opens the store at `root/data/knowledge/<64-hex project id>.json`.
    pub fn open(root: &Path, project_id: &str) -> Result<Self> {
        ensure!(
            project_id.len() == 64
                && project_id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f')),
            "project id must be 64 lowercase hex characters"
        );
        let dir = root.join("knowledge");
        state::private_dir(&dir)?;
        let path = dir.join(format!("{project_id}.json"));
        let data = if path.exists() {
            state::read(&path)?
        } else {
            Knowledge::default()
        };
        Ok(Self { path, data })
    }

    pub fn save(&self) -> Result<()> {
        state::write(&self.path, &self.data, false)
    }

    /// Inserts or updates an item; its id is derived from the normalized name.
    pub fn upsert_item(
        &mut self,
        kind: &str,
        name: &str,
        summary: &str,
        aliases: Vec<String>,
        facts: Vec<String>,
    ) -> Result<String> {
        ensure!(!name.trim().is_empty(), "item name is empty");
        let id = digest(&["item", &norm(name)]);
        match self.data.items.iter_mut().find(|i| i.id == id) {
            Some(item) => {
                item.kind = kind.to_string();
                item.summary = summary.to_string();
                item.aliases = aliases;
                item.facts = facts;
                item.retired = false;
            }
            None => self.data.items.push(Item {
                id: id.clone(),
                kind: kind.to_string(),
                name: name.trim().to_string(),
                summary: summary.to_string(),
                aliases,
                facts,
                retired: false,
                updated_ms: now_ms(),
            }),
        }
        self.data
            .items
            .iter_mut()
            .find(|i| i.id == id)
            .unwrap()
            .updated_ms = now_ms();
        Ok(id)
    }

    fn item_index(&self, name: &str) -> Result<usize> {
        let key = norm(name);
        let hits: Vec<usize> = self
            .data
            .items
            .iter()
            .enumerate()
            .filter(|(_, i)| !i.retired && norm(&i.name) == key)
            .map(|(n, _)| n)
            .collect();
        match hits.len() {
            0 => bail!("no active item matches {name:?}"),
            1 => Ok(hits[0]),
            _ => bail!(
                "ambiguous name {name:?}: {}",
                hits.iter()
                    .map(|&n| format!("{} ({})", self.data.items[n].name, self.data.items[n].id))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    /// Exact case-insensitive lookup by name; fails on zero matches or on
    /// ambiguous names shared across active items.
    pub fn lookup(&self, name: &str) -> Result<&Item> {
        Ok(&self.data.items[self.item_index(name)?])
    }

    pub fn lookup_id(&self, id: &str) -> Result<usize> {
        self.data
            .items
            .iter()
            .position(|i| i.id == id)
            .with_context(|| format!("no item with id {id}"))
    }

    /// Case-insensitive substring search over name, aliases, summary, and facts.
    pub fn search(&self, query: &str) -> Vec<&Item> {
        let q = norm(query);
        self.data
            .items
            .iter()
            .filter(|i| {
                !i.retired
                    && (norm(&i.name).contains(&q)
                        || norm(&i.summary).contains(&q)
                        || i.aliases.iter().any(|a| norm(a).contains(&q))
                        || i.facts.iter().any(|f| norm(f).contains(&q)))
            })
            .collect()
    }

    fn incident(edge: &Edge, id: &str) -> bool {
        edge.from == id || edge.to == id
    }

    /// Marks an item retired and drops every edge touching it.
    pub fn retire_item(&mut self, id: &str) -> Result<()> {
        let n = self.lookup_id(id)?;
        self.data.items[n].retired = true;
        self.data.items[n].updated_ms = now_ms();
        self.data.edges.retain(|e| !Self::incident(e, id));
        Ok(())
    }

    /// Removes an item and every edge touching it.
    pub fn remove_item(&mut self, id: &str) -> Result<()> {
        let n = self.lookup_id(id)?;
        self.data.items.remove(n);
        self.data.edges.retain(|e| !Self::incident(e, id));
        Ok(())
    }

    /// Creates, or re-notes, a relation uniquely keyed by from/relation/to.
    pub fn link(&mut self, from: &str, to: &str, relation: &str, note: &str) -> Result<String> {
        ensure!(!relation.trim().is_empty(), "relation is empty");
        self.lookup_id(from)
            .map_err(|_| anyhow::anyhow!("unknown item {from:?}"))?;
        self.lookup_id(to)
            .map_err(|_| anyhow::anyhow!("unknown item {to:?}"))?;
        let id = digest(&["edge", from, &norm(relation), to]);
        match self.data.edges.iter_mut().find(|e| e.id == id) {
            Some(edge) => edge.note = note.to_string(),
            None => self.data.edges.push(Edge {
                id: id.clone(),
                from: from.to_string(),
                to: to.to_string(),
                relation: relation.trim().to_string(),
                note: note.to_string(),
            }),
        }
        Ok(id)
    }

    pub fn unlink(&mut self, edge_id: &str) -> Result<()> {
        let before = self.data.edges.len();
        self.data.edges.retain(|e| e.id != edge_id);
        ensure!(self.data.edges.len() < before, "no edge with id {edge_id}");
        Ok(())
    }

    /// Upserts a note by stable id or by title; returns the stable id.
    pub fn upsert_note(&mut self, id: &str, title: &str, text: &str) -> Result<String> {
        ensure!(!title.trim().is_empty(), "note title is empty");
        let pos = (!id.is_empty())
            .then(|| self.data.notes.iter().position(|n| n.id == id))
            .flatten()
            .or_else(|| {
                self.data
                    .notes
                    .iter()
                    .position(|n| norm(&n.title) == norm(title))
            });
        match pos {
            Some(i) => {
                self.data.notes[i].text = text.to_string();
                Ok(self.data.notes[i].id.clone())
            }
            None => {
                let stable = digest(&["note", &norm(title)]);
                self.data.notes.push(Note {
                    id: stable.clone(),
                    title: title.trim().to_string(),
                    text: text.to_string(),
                });
                Ok(stable)
            }
        }
    }

    pub fn remove_note(&mut self, id: &str) -> Result<()> {
        let before = self.data.notes.len();
        self.data.notes.retain(|n| n.id != id);
        ensure!(self.data.notes.len() < before, "no note with id {id}");
        Ok(())
    }

    /// Replaces the plan; blank lines are dropped.
    pub fn set_plan(&mut self, lines: Vec<String>) {
        self.data.plan = lines
            .into_iter()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
    }
}
