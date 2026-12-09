use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result};
use serde_json::{Value, json};

pub struct Trace {
    file: File,
    start: Instant,
    reviewer: bool,
}

impl Trace {
    pub fn create(path: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("create new trace at {}", path.display()))?;
        Ok(Self {
            file,
            start: Instant::now(),
            reviewer: false,
        })
    }

    /// Reviewer requests share the session audit file but never contribute model history or turn metrics.
    pub fn reviewer(&self) -> Result<Self> {
        Ok(Self {
            file: self.file.try_clone()?,
            start: self.start,
            reviewer: true,
        })
    }

    pub fn record(&mut self, event: &str, data: Value) -> Result<()> {
        let (event, data) = if self.reviewer {
            if event != "request_end" {
                return Ok(());
            }
            (
                "review_usage",
                json!({
                    "input_tokens": data["usage"]["prompt_tokens"].as_u64(),
                    "output_tokens": data["usage"]["completion_tokens"].as_u64()
                }),
            )
        } else {
            (event, data)
        };
        let mut bytes = serde_json::to_vec(&json!({
            "schema": 1,
            "elapsed_ms": self.start.elapsed().as_secs_f64() * 1000.0,
            "event": event,
            "data": data,
        }))?;
        bytes.push(b'\n');
        self.file.write_all(&bytes).context("write trace event")
    }
}

pub fn read(path: &Path) -> Result<Vec<Value>> {
    read_rows(path, |line| serde_json::from_slice(line).map(Some))
}

pub fn file_patches(path: &Path) -> Result<Vec<String>> {
    read_rows(path, |line| {
        // Most trace rows contain model messages. Only decode candidate rows
        // when reopening a transcript to show its saved edits.
        if !std::str::from_utf8(line).is_ok_and(|text| text.contains("\"file_patch\"")) {
            return Ok(None);
        }
        let row: Value = serde_json::from_slice(line)?;
        Ok(if row["event"] == "file_patch" {
            row["data"].as_str().map(str::to_owned)
        } else {
            None
        })
    })
}

/// Old traces already contain provider token counts, even when they lack generation timing.
pub fn turn_metrics(
    row: &Value,
    protocol: crate::model::Protocol,
) -> Option<crate::model::TurnMetrics> {
    let data = &row["data"];
    match row["event"].as_str()? {
        "turn_metrics" => serde_json::from_value(data.clone()).ok(),
        "request_end" if data["terminal_event"].as_bool() != Some(false) => Some(
            crate::model::TurnMetrics::from_usage(&data["usage"], protocol),
        ),
        _ => None,
    }
}

pub fn latest_metrics(
    path: &Path,
    protocol: crate::model::Protocol,
) -> Result<Option<crate::model::TurnMetrics>> {
    let mut rows = read_rows(path, |line| {
        if !std::str::from_utf8(line)
            .is_ok_and(|s| s.contains("\"turn_metrics\"") || s.contains("\"request_end\""))
        {
            return Ok(None);
        }
        Ok(turn_metrics(&serde_json::from_slice(line)?, protocol))
    })?;
    Ok(rows.pop())
}

fn read_rows<T>(
    path: &Path,
    decode: impl Fn(&[u8]) -> serde_json::Result<Option<T>>,
) -> Result<Vec<T>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut rows = Vec::new();
    for line in BufReader::new(file).split(b'\n') {
        let line = line?;
        if line.is_empty() {
            continue;
        }
        match decode(&line) {
            Ok(Some(row)) => rows.push(row),
            Ok(None) => {}
            Err(error) if error.is_eof() => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(rows)
}

#[cfg(test)]
mod metrics_tests {
    use super::*;

    #[test]
    fn reviewer_usage_is_separate_from_the_conversation_and_main_turn_metrics() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trace");
        let mut main = Trace::create(&path).unwrap();
        let mut reviewer = main.reviewer().unwrap();
        reviewer
            .record("provider_state", json!({"text":"private reviewer output"}))
            .unwrap();
        reviewer
            .record("turn_metrics", json!({"context_tokens":40}))
            .unwrap();
        reviewer
            .record(
                "request_end",
                json!({"usage":{"prompt_tokens":37,"completion_tokens":3}}),
            )
            .unwrap();
        main.record("message", json!({"role":"user","content":"inspect"}))
            .unwrap();
        let rows = read(&path).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["event"], "review_usage");
        assert_eq!(rows[0]["data"]["output_tokens"], 3);
        assert_eq!(rows[1]["event"], "message");
    }

    #[test]
    fn resume_uses_the_latest_turn_and_prefers_its_measured_rate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trace.jsonl");
        let mut trace = Trace::create(&path).unwrap();
        trace
            .record(
                "request_end",
                json!({"usage":{"prompt_tokens":12,"completion_tokens":2}}),
            )
            .unwrap();
        assert_eq!(
            latest_metrics(&path, crate::model::Protocol::ChatCompletions)
                .unwrap()
                .unwrap()
                .context_tokens,
            Some(14)
        );
        trace
            .record(
                "request_end",
                json!({"usage":{"prompt_tokens":120,"completion_tokens":6}}),
            )
            .unwrap();
        let measured = crate::model::TurnMetrics {
            context_tokens: Some(126),
            generation_tokens_per_second: Some(8.0),
            ..Default::default()
        };
        trace.record("turn_metrics", json!(measured)).unwrap();
        let actual = latest_metrics(&path, crate::model::Protocol::ChatCompletions)
            .unwrap()
            .unwrap();
        assert_eq!(
            (actual.context_tokens, actual.generation_tokens_per_second),
            (Some(126), Some(8.0))
        );
    }
}
