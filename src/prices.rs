use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, ensure};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::model::Protocol;
use crate::state;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Rate {
    pub input_per_million: f64,
    pub cached_per_million: f64,
    pub output_per_million: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub endpoint: String,
    pub model: String,
    pub rate: Rate,
    /// Existing and user-entered prices are explicit local overrides, not provider quotes.
    #[serde(default)]
    pub source: Source,
    /// Milliseconds since the Unix epoch; zero means this predates source tracking.
    #[serde(default)]
    pub updated_at_ms: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    #[default]
    LocalOverride,
}

#[derive(Clone, Debug, Serialize)]
pub struct RefreshDiagnostic {
    pub automatic_refresh: bool,
    pub source: &'static str,
    pub documentation: Option<&'static str>,
    pub message: String,
}

/// The direct provider model-list APIs do not document per-token rate fields. The public pricing pages are human
/// documentation rather than a supported machine-readable rate endpoint, so this command never scrapes them.
pub fn refresh_diagnostic(endpoint: &str, protocol: Protocol) -> RefreshDiagnostic {
    let parsed = Url::parse(endpoint).ok();
    let official = match (parsed.as_ref().and_then(Url::host_str), protocol) {
        (Some("api.openai.com"), Protocol::OpenAiResponses | Protocol::ChatCompletions) => Some((
            "OpenAI pricing documentation",
            "https://platform.openai.com/pricing",
        )),
        (Some("api.anthropic.com"), Protocol::AnthropicMessages) => Some((
            "Anthropic Claude API pricing documentation",
            "https://platform.claude.com/docs/en/about-claude/pricing",
        )),
        _ => None,
    };
    let documentation = official.map(|(_, url)| url);
    RefreshDiagnostic {
        automatic_refresh: false,
        source: "local override required",
        documentation,
        message: if documentation.is_some() {
            "The first-party model-list API does not expose documented machine-readable token rates. No external price list was fetched; saved rates are local overrides. Use `models prices MODEL --input RATE --output RATE` to set an estimate."
        } else {
            "No first-party pricing metadata adapter is configured for this endpoint. No external price list was fetched; saved rates are local overrides. Use `models prices MODEL --input RATE --output RATE` to set an estimate."
        }
        .into(),
    }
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
        // Provider responses are kept in their native usage shape. Accept the common
        // Chat Completions, OpenAI Responses, and Anthropic Messages field names here.
        let chat_input = usage["prompt_tokens"].as_u64();
        let input = if let Some(input) = chat_input {
            input
        } else {
            usage["input_tokens"]
                .as_u64()?
                .checked_add(
                    usage["cache_read_input_tokens"]
                        .as_u64()
                        .unwrap_or_default(),
                )?
                .checked_add(
                    usage["cache_creation_input_tokens"]
                        .as_u64()
                        .unwrap_or_default(),
                )?
        };
        let output = usage["completion_tokens"]
            .as_u64()
            .or_else(|| usage["output_tokens"].as_u64())?;
        let cached = if chat_input.is_some() {
            usage["prompt_tokens_details"]["cached_tokens"]
                .as_u64()
                .unwrap_or_default()
        } else {
            usage["input_tokens_details"]["cached_tokens"]
                .as_u64()
                .or_else(|| usage["cache_read_input_tokens"].as_u64())
                .unwrap_or_default()
        }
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
    ) -> Result<(u64, f64)> {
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
            return Ok((max_completion, reserved_input));
        }
        let count =
            ((remaining - reserved_input) * 1_000_000.0 / self.output_per_million).floor() as u64;
        ensure!(count > 0, "remaining spend budget cannot fund a completion");
        let limit = max_completion.min(count);
        let estimated = reserved_input + limit as f64 * self.output_per_million / 1_000_000.0;
        Ok((limit, estimated))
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
    let mut entry = entry;
    entry.source = Source::LocalOverride;
    entry.updated_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX);
    entries.retain(|old| {
        !(old.endpoint.trim_end_matches('/') == entry.endpoint.trim_end_matches('/')
            && old.model == entry.model)
    });
    entries.push(entry);
    state::private_dir(data)?;
    state::write(&data.join("prices.json"), &entries, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rate() -> Rate {
        Rate {
            input_per_million: 1.0,
            cached_per_million: 0.25,
            output_per_million: 2.0,
        }
    }

    #[test]
    fn charges_chat_completions_and_responses_usage_shapes() {
        let rate = rate();
        let chat = serde_json::json!({
            "prompt_tokens": 10,
            "completion_tokens": 5,
            "prompt_tokens_details": {"cached_tokens": 4}
        });
        let responses = serde_json::json!({
            "input_tokens": 10,
            "output_tokens": 5,
            "input_tokens_details": {"cached_tokens": 4}
        });
        assert_eq!(rate.charge(&chat), Some(0.000017));
        assert_eq!(rate.charge(&responses), Some(0.000017));
    }

    #[test]
    fn charges_anthropic_cache_reads_and_rejects_missing_usage() {
        let rate = rate();
        let anthropic = serde_json::json!({
            "input_tokens": 10,
            "output_tokens": 5,
            "cache_read_input_tokens": 4,
            "cache_creation_input_tokens": 2
        });
        assert_eq!(rate.charge(&anthropic), Some(0.000023));
        assert_eq!(rate.charge(&serde_json::json!({"input_tokens": 10})), None);
    }

    #[test]
    fn price_set_replaces_a_rate_for_the_same_normalized_endpoint_and_model() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("state");
        let entry = Entry {
            endpoint: "https://api.example.com/v1".into(),
            model: "model-a".into(),
            rate: rate(),
            source: Source::LocalOverride,
            updated_at_ms: 0,
        };
        set(&data, entry.clone()).unwrap();
        set(
            &data,
            Entry {
                endpoint: "https://api.example.com/v1/".into(),
                rate: Rate {
                    input_per_million: 3.0,
                    cached_per_million: 1.0,
                    output_per_million: 4.0,
                },
                source: Source::LocalOverride,
                updated_at_ms: 0,
                ..entry
            },
        )
        .unwrap();
        let entries = load(&data).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].rate.input_per_million, 3.0);
        assert_eq!(entries[0].source, Source::LocalOverride);
        assert!(entries[0].updated_at_ms > 0);
    }

    #[test]
    fn legacy_prices_are_local_overrides_and_refresh_does_not_claim_api_rates() {
        let legacy: Entry = serde_json::from_str(
            r#"{"endpoint":"https://api.example.com/v1","model":"m","rate":{"input_per_million":1.0,"cached_per_million":1.0,"output_per_million":2.0}}"#,
        )
        .unwrap();
        assert_eq!(legacy.source, Source::LocalOverride);
        assert_eq!(legacy.updated_at_ms, 0);

        let diagnostic = refresh_diagnostic("https://api.openai.com/v1", Protocol::OpenAiResponses);
        assert!(!diagnostic.automatic_refresh);
        assert_eq!(diagnostic.source, "local override required");
        assert_eq!(
            diagnostic.documentation,
            Some("https://platform.openai.com/pricing")
        );
        assert!(
            diagnostic
                .message
                .contains("No external price list was fetched")
        );

        let custom =
            refresh_diagnostic("https://gateway.example.com/v1", Protocol::ChatCompletions);
        assert_eq!(custom.source, "local override required");
        assert_eq!(custom.documentation, None);
    }
}
