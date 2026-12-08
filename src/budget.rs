use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::prices::Rate;
use crate::state;

#[derive(Deserialize, Serialize)]
struct Ledger {
    remaining: f64,
    allow_unpriced: bool,
    #[serde(default)]
    limit: Option<f64>,
}

pub struct Budget {
    path: PathBuf,
    allow_unpriced: bool,
}

pub struct Reservation<'a> {
    budget: &'a Budget,
    estimated: f64,
}

fn locked_ledger(path: &Path) -> Result<(File, Ledger)> {
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path.with_extension("lock"))?;
    lock.lock()?;
    Ok((lock, state::read(path)?))
}

impl Budget {
    pub fn start(directory: &Path, max: f64, allow_unpriced: bool) -> Result<Self> {
        let path = directory.join("budget.json");
        let ledger = Ledger {
            remaining: max,
            allow_unpriced,
            limit: Some(max),
        };
        state::write(&path, &ledger, true)?;
        Ok(Self {
            path,
            allow_unpriced,
        })
    }

    pub fn inherit(directory: &Path) -> Result<Option<Self>> {
        let path = directory.join("budget.json");
        let ledger = match state::read::<Ledger>(&path) {
            Ok(ledger) => ledger,
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        Ok(Some(Self {
            path,
            allow_unpriced: ledger.allow_unpriced,
        }))
    }

    pub fn reserve(
        &self,
        rate: Option<Rate>,
        limit: u64,
        messages: &[Value],
        tools: &[Value],
    ) -> Result<(u64, Option<Reservation<'_>>)> {
        let Some(rate) = rate else {
            ensure!(
                self.allow_unpriced,
                "model price unavailable for the shared spend budget"
            );
            let (_lock, ledger) = locked_ledger(&self.path)?;
            if ledger.remaining < 0.0 {
                return Err(
                    anyhow::Error::new(crate::run_store::Outcome::BudgetExceeded)
                        .context("estimated spend budget exhausted"),
                );
            }
            return Ok((limit, None));
        };
        let (_lock, mut ledger) = locked_ledger(&self.path)?;
        let (limit, estimated) = rate
            .reserve(ledger.remaining, limit, messages, tools)
            .map_err(|error| {
                anyhow::Error::new(crate::run_store::Outcome::BudgetExceeded).context(error)
            })?;
        ledger.remaining -= estimated;
        state::write(&self.path, &ledger, false)?;
        Ok((
            limit,
            Some(Reservation {
                budget: self,
                estimated,
            }),
        ))
    }

    pub fn tighten(&self, cap: f64) -> Result<()> {
        let (_lock, mut ledger) = locked_ledger(&self.path)?;
        match ledger.limit {
            Some(limit) if cap < limit => {
                ledger.remaining -= limit - cap;
                ledger.limit = Some(cap);
            }
            Some(_) => return Ok(()),
            None => ledger.remaining = ledger.remaining.min(cap),
        }
        state::write(&self.path, &ledger, false)?;
        if ledger.remaining < 0.0 {
            return Err(
                anyhow::Error::new(crate::run_store::Outcome::BudgetExceeded)
                    .context("previous requests already exceed the new spend cap"),
            );
        }
        Ok(())
    }
}

impl Reservation<'_> {
    pub fn settle(self, actual: Option<f64>) -> Result<()> {
        // Keep an uncertain charge reserved if a process stops mid-request or usage is absent.
        let actual = actual
            .filter(|cost| cost.is_finite() && *cost >= 0.0)
            .context("missing model usage for the spend budget")?;
        let path = &self.budget.path;
        let (_lock, mut ledger) = locked_ledger(path)?;
        ledger.remaining += self.estimated - actual;
        state::write(path, &ledger, false)?;
        if ledger.remaining < -0.000000001 {
            return Err(
                anyhow::Error::new(crate::run_store::Outcome::BudgetExceeded)
                    .context("estimated spend budget exhausted"),
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn continuation_cap_keeps_prior_spend_and_cannot_replenish_it() {
        let dir = tempfile::tempdir().unwrap();
        let budget = Budget::start(dir.path(), 1.0, false).unwrap();
        let rate = Rate {
            input_per_million: 1.0,
            cached_per_million: 0.0,
            output_per_million: 1.0,
        };
        let (_, prior) = budget.reserve(Some(rate), 100, &[], &[]).unwrap();
        prior.unwrap().settle(Some(0.6)).unwrap();
        let continuation = Budget::inherit(dir.path()).unwrap().unwrap();
        continuation.tighten(0.75).unwrap();
        continuation.tighten(2.0).unwrap();
        let (_, state) = locked_ledger(&continuation.path).unwrap();
        assert!((state.remaining - 0.15).abs() < 1e-9);
        assert_eq!(state.limit, Some(0.75));
    }

    #[test]
    fn worker_and_leader_cannot_reserve_the_same_budget() {
        let dir = tempfile::tempdir().unwrap();
        let budget = Budget::start(dir.path(), 0.000_620, false).unwrap();
        let worker = Budget::inherit(dir.path()).unwrap().unwrap();
        let rate = Rate {
            input_per_million: 1.0,
            cached_per_million: 0.0,
            output_per_million: 1.0,
        };
        let (_, first) = budget.reserve(Some(rate), 100, &[], &[]).unwrap();
        assert!(worker.reserve(Some(rate), 100, &[], &[]).is_err());
        first.unwrap().settle(Some(0.000_010)).unwrap();
        let (_, second) = worker.reserve(Some(rate), 100, &[], &[]).unwrap();
        assert!(budget.reserve(Some(rate), 100, &[], &[]).is_err());
        assert!(second.unwrap().settle(None).is_err());
        assert!(budget.reserve(Some(rate), 100, &[], &[]).is_err());
        assert!(worker.reserve(None, 100, &[], &[]).is_err());
    }
}
