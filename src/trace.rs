use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result};
use serde_json::{Value, json};

pub struct Trace {
    file: File,
    start: Instant,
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
        })
    }

    pub fn record(&mut self, event: &str, data: Value) -> Result<()> {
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
