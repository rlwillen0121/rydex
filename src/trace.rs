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

pub fn read(path: &Path) -> Result<Vec<Value>> {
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
        match serde_json::from_slice(&line) {
            Ok(row) => rows.push(row),
            Err(error) if error.is_eof() => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(rows)
}
