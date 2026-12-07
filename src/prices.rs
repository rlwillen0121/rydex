use std::path::Path;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::state;

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Rate {
    pub input_per_million: f64,
    pub cached_per_million: f64,
    pub output_per_million: f64,
}

#[derive(Serialize, Deserialize)]
pub struct Entry {
    pub endpoint: String,
    pub model: String,
    pub rate: Rate,
}

impl Rate {
    pub fn validate(self) -> Result<()> {
        ensure!(
            [
                self.input_per_million,
                self.cached_per_million,
                self.output_per_million
            ]
            .iter()
            .all(|rate| rate.is_finite() && *rate >= 0.0),
            "prices must be finite and nonnegative"
        );
        Ok(())
    }

    pub fn charge(self, usage: &Value) -> Option<f64> {
        let input = usage["prompt_tokens"].as_u64()?;
        let output = usage["completion_tokens"].as_u64()?;
        let cached = usage["prompt_tokens_details"]["cached_tokens"]
            .as_u64()
            .unwrap_or_default()
            .min(input);
        Some(
            ((input - cached) as f64 * self.input_per_million
                + cached as f64 * self.cached_per_million
                + output as f64 * self.output_per_million)
                / 1_000_000.0,
        )
    }

    pub fn reserve(
        self,
        remaining: f64,
        max_completion: u64,
        messages: &[Value],
        tools: &[Value],
    ) -> Result<u64> {
        let input_ceiling =
            serde_json::to_vec(messages)?.len() + serde_json::to_vec(tools)?.len() + 512;
        let reserved_input = input_ceiling as f64
            * self.input_per_million.max(self.cached_per_million)
            / 1_000_000.0;
        ensure!(
            remaining >= reserved_input,
            "estimated input exceeds remaining spend budget"
        );
        if self.output_per_million == 0.0 {
            return Ok(max_completion);
        }
        let count =
            ((remaining - reserved_input) * 1_000_000.0 / self.output_per_million).floor() as u64;
        ensure!(count > 0, "remaining spend budget cannot fund a completion");
        Ok(max_completion.min(count))
    }
}

pub fn load(data: &Path) -> Result<Vec<Entry>> {
    let path = data.join("prices.json");
    if path.is_file() {
        let entries: Vec<Entry> = state::read(&path)?;
        for entry in &entries {
            entry.rate.validate()?;
        }
        Ok(entries)
    } else {
        Ok(Vec::new())
    }
}

pub fn get(data: &Path, endpoint: &str, model: &str) -> Result<Option<Rate>> {
    Ok(load(data)?
        .into_iter()
        .find(|entry| {
            entry.endpoint.trim_end_matches('/') == endpoint.trim_end_matches('/')
                && entry.model == model
        })
        .map(|entry| entry.rate))
}

pub fn set(data: &Path, entry: Entry) -> Result<()> {
    entry.rate.validate()?;
    let mut entries = load(data)?;
    entries.retain(|old| {
        !(old.endpoint.trim_end_matches('/') == entry.endpoint.trim_end_matches('/')
            && old.model == entry.model)
    });
    entries.push(entry);
    state::write(&data.join("prices.json"), &entries, false)
}
