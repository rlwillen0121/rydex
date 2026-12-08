//! Small, local usage summaries for persisted run traces.
//!
//! Usage deliberately reads the harness' own run metadata and JSONL traces. It
//! does not query provider subscription APIs or require a provider SDK.

use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use clap::ValueEnum;
use serde::Serialize;
use serde_json::Value;

use crate::prices::Entry;
use crate::run_store::RunRecord;

pub const DEFAULT_LIMIT: usize = 500;
pub const MAX_LIMIT: usize = 2_000;
#[cfg(test)]
const DAY_MS: u64 = 86_400_000;

pub(crate) fn timestamp_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum UsageRange {
    Day,
    Week,
    Month,
    All,
}

#[derive(Clone, Debug)]
pub(crate) struct UsageFilter {
    pub range: Option<UsageRange>,
    pub month: Option<String>,
    pub limit: usize,
    now_ms: u64,
}

impl UsageFilter {
    pub(crate) fn label(&self) -> String {
        self.month.clone().unwrap_or_else(|| {
            match self.range.unwrap_or(UsageRange::All) {
                UsageRange::Day => "day",
                UsageRange::Week => "week",
                UsageRange::Month => "month",
                UsageRange::All => "all",
            }
            .to_owned()
        })
    }

    pub(crate) fn new(
        range: Option<UsageRange>,
        month: Option<String>,
        limit: Option<usize>,
        now_ms: u64,
    ) -> Result<Self> {
        ensure!(
            range.is_none() || month.is_none(),
            "give --range or --month, not both"
        );
        let limit = limit.unwrap_or(DEFAULT_LIMIT);
        ensure!(
            (1..=MAX_LIMIT).contains(&limit),
            "--limit must be from 1 to {MAX_LIMIT}"
        );
        if let Some(month) = month.as_deref() {
            parse_month(month)?;
        }
        Ok(Self {
            range,
            month,
            limit,
            now_ms,
        })
    }

    fn bounds(&self) -> Result<Option<(u64, Option<u64>)>> {
        if let Some(month) = self.month.as_deref() {
            let (start, end) = month_window(month)?;
            return Ok(Some((start, Some(end))));
        }
        let (year, month, day, weekday) = local_date(self.now_ms)?;
        let until = self.now_ms.saturating_add(1);
        let (start_year, start_month, start_day) = match self.range.unwrap_or(UsageRange::All) {
            UsageRange::All => return Ok(None),
            UsageRange::Day => (year, month, day),
            UsageRange::Week => {
                let local_epoch_day = days_from_civil(year, month, day);
                let monday_offset = (weekday + 6) % 7;
                civil_from_days(local_epoch_day - monday_offset as i64)
            }
            UsageRange::Month => (year, month, 1),
        };
        let start = local_midnight_ms(start_year, start_month, start_day)?;
        Ok(Some((start, Some(until))))
    }
}

/// Select the newest runs in scope. The limit applies to run rows, including
/// team reports, matching the shape of the exported CSV.
pub(crate) fn select_runs<'a>(
    runs: &'a [RunRecord],
    project_filter: Option<&Path>,
    all_projects: bool,
    filter: &UsageFilter,
) -> Result<(Vec<&'a RunRecord>, bool)> {
    let bounds = filter.bounds()?;
    let mut selected = runs
        .iter()
        .filter(|run| all_projects || project_filter.is_none_or(|path| path == run.project))
        .filter(|run| {
            bounds.is_none_or(|(start, end)| {
                run.created_ms >= start && end.is_none_or(|end| run.created_ms < end)
            })
        })
        .collect::<Vec<_>>();
    selected.sort_by(|a, b| {
        b.created_ms
            .cmp(&a.created_ms)
            .then_with(|| b.id.cmp(&a.id))
    });
    let truncated = selected.len() > filter.limit;
    selected.truncate(filter.limit);
    Ok((selected, truncated))
}

/// Compute an exclusive `[start, end)` window for a local calendar month.
pub(crate) fn month_window(value: &str) -> Result<(u64, u64)> {
    let (year, month) = parse_month(value)?;
    let start = local_midnight_ms(year, month, 1)?;
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    Ok((start, local_midnight_ms(next_year, next_month, 1)?))
}

fn parse_month(value: &str) -> Result<(i64, i64)> {
    let Some((year, month)) = value.split_once('-') else {
        bail!("--month takes a month as YYYY-MM, for example 2026-11");
    };
    ensure!(
        year.len() == 4 && year.starts_with('2') && month.len() == 2,
        "--month takes a month as YYYY-MM, for example 2026-11"
    );
    let year = year
        .parse::<i64>()
        .map_err(|_| anyhow::anyhow!("--month takes a month as YYYY-MM, for example 2026-11"))?;
    let month = month
        .parse::<i64>()
        .map_err(|_| anyhow::anyhow!("--month takes a month as YYYY-MM, for example 2026-11"))?;
    ensure!(
        (1..=12).contains(&month),
        "--month month must be from 01 to 12"
    );
    Ok((year, month))
}

/// Return the local date and weekday (Sunday = 0) for an epoch timestamp.
fn local_date(timestamp_ms: u64) -> Result<(i64, i64, i64, u32)> {
    let seconds = (timestamp_ms / 1_000).to_string();
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    let output = std::process::Command::new("date")
        .arg("-r")
        .arg(seconds)
        .arg("+%Y-%m-%d %w")
        .output()
        .context("run date to determine local usage range")?;
    #[cfg(not(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    )))]
    let output = std::process::Command::new("date")
        .arg("-d")
        .arg(format!("@{seconds}"))
        .arg("+%Y-%m-%d %w")
        .output()
        .context("run date to determine local usage range")?;
    ensure!(
        output.status.success(),
        "date could not determine local usage range"
    );
    let output = String::from_utf8(output.stdout).context("date returned invalid UTF-8")?;
    let mut fields = output.split_whitespace();
    let date = fields
        .next()
        .context("date returned no local calendar date")?;
    let weekday = fields
        .next()
        .context("date returned no local weekday")?
        .parse::<u32>()
        .context("date returned an invalid local weekday")?;
    let mut date = date.split('-');
    let year = date
        .next()
        .context("date returned an invalid local date")?
        .parse::<i64>()
        .context("date returned an invalid local year")?;
    let month = date
        .next()
        .context("date returned an invalid local date")?
        .parse::<i64>()
        .context("date returned an invalid local month")?;
    let day = date
        .next()
        .context("date returned an invalid local date")?
        .parse::<i64>()
        .context("date returned an invalid local day")?;
    ensure!(
        weekday <= 6 && (1..=12).contains(&month) && (1..=31).contains(&day),
        "date returned an invalid local calendar date"
    );
    Ok((year, month, day, weekday))
}

/// Convert a local civil midnight to epoch milliseconds with the system time zone.
fn local_midnight_ms(year: i64, month: i64, day: i64) -> Result<u64> {
    let input = format!("{year:04}-{month:02}-{day:02} 00:00:00");
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    let output = std::process::Command::new("date")
        .args(["-j", "-f", "%Y-%m-%d %H:%M:%S"])
        .arg(&input)
        .arg("+%s")
        .output()
        .context("run date to determine local usage boundary")?;
    #[cfg(not(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    )))]
    let output = std::process::Command::new("date")
        .arg("-d")
        .arg(&input)
        .arg("+%s")
        .output()
        .context("run date to determine local usage boundary")?;
    ensure!(
        output.status.success(),
        "date could not determine local usage boundary for {input}"
    );
    let output = String::from_utf8(output.stdout).context("date returned invalid UTF-8")?;
    let seconds = output
        .trim()
        .parse::<u64>()
        .context("date returned an invalid local usage boundary")?;
    seconds
        .checked_mul(1_000)
        .context("local usage boundary is out of range")
}

// Gregorian calendar conversions (proleptic Gregorian), adapted from Howard
// Hinnant's civil calendar algorithms, used for local week-boundary arithmetic.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let shifted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    (year, month, day)
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct UsageTotals {
    pub runs: usize,
    pub calls: u64,
    pub prompt_tokens: u64,
    pub cached_prompt_tokens: u64,
    pub completion_tokens: u64,
    pub priced_calls: usize,
    pub unknown_cost_calls: u64,
    pub estimated_usd: f64,
    pub cost_complete: bool,
}

impl Default for UsageTotals {
    fn default() -> Self {
        Self {
            runs: 0,
            calls: 0,
            prompt_tokens: 0,
            cached_prompt_tokens: 0,
            completion_tokens: 0,
            priced_calls: 0,
            unknown_cost_calls: 0,
            estimated_usd: 0.0,
            cost_complete: true,
        }
    }
}

impl UsageTotals {
    pub(crate) fn merge(&mut self, other: &Self) {
        self.runs += other.runs;
        self.calls += other.calls;
        self.prompt_tokens += other.prompt_tokens;
        self.cached_prompt_tokens += other.cached_prompt_tokens;
        self.completion_tokens += other.completion_tokens;
        self.priced_calls += other.priced_calls;
        self.unknown_cost_calls += other.unknown_cost_calls;
        self.estimated_usd += other.estimated_usd;
        self.cost_complete &= other.cost_complete;
    }
}

/// Read usage from `request_end` trace rows and recompute missing costs from
/// first-party prices. Recorded costs remain the source when present.
pub(crate) fn totals_for_run(run: &RunRecord, rows: &[Value], prices: &[Entry]) -> UsageTotals {
    let mut totals = UsageTotals {
        runs: 1,
        ..UsageTotals::default()
    };
    let mut costs = std::collections::BTreeMap::<u64, Option<f64>>::new();
    for row in rows.iter().filter(|row| row["event"] == "usage_cost") {
        let data = &row["data"];
        if let Some(turn) = data["turn"].as_u64() {
            costs.insert(
                turn,
                data["estimated_usd"]
                    .as_f64()
                    .filter(|cost| cost.is_finite() && *cost >= 0.0),
            );
        }
    }

    let mut fallback_turn = 0_u64;
    for row in rows.iter().filter(|row| row["event"] == "request_end") {
        let data = &row["data"];
        let usage = &data["usage"];
        let turn = data["turn"].as_u64().unwrap_or(fallback_turn);
        fallback_turn = fallback_turn.saturating_add(1);
        totals.calls += 1;
        totals.prompt_tokens += usage["prompt_tokens"]
            .as_u64()
            .or_else(|| usage["input_tokens"].as_u64())
            .unwrap_or_default();
        totals.cached_prompt_tokens += usage["prompt_tokens_details"]["cached_tokens"]
            .as_u64()
            .or_else(|| usage["input_tokens_details"]["cached_tokens"].as_u64())
            .or_else(|| usage["cache_read_input_tokens"].as_u64())
            .unwrap_or_default();
        totals.completion_tokens += usage["completion_tokens"]
            .as_u64()
            .or_else(|| usage["output_tokens"].as_u64())
            .unwrap_or_default();

        let model = data["returned_model"].as_str().unwrap_or(&run.model);
        let saved = costs.get(&turn).and_then(|cost| *cost);
        let recalculated = prices
            .iter()
            .find(|entry| {
                entry.model == model
                    && entry.endpoint.trim_end_matches('/') == run.endpoint.trim_end_matches('/')
            })
            .and_then(|entry| entry.rate.charge(usage))
            .filter(|cost| cost.is_finite() && *cost >= 0.0);
        if let Some(cost) = saved.or(recalculated) {
            totals.priced_calls += 1;
            totals.estimated_usd += cost;
        } else {
            totals.unknown_cost_calls += 1;
            totals.cost_complete = false;
        }
    }
    totals
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct RunSummary {
    pub run_id: String,
    pub project: String,
    pub number: Option<u64>,
    pub status: &'static str,
    pub created_ms: u64,
    pub model: String,
    pub effort: String,
    pub role: String,
    pub team_run_id: Option<String>,
    #[serde(flatten)]
    pub totals: UsageTotals,
}

impl RunSummary {
    pub(crate) fn new(run: &RunRecord, status: &'static str, totals: UsageTotals) -> Self {
        Self {
            run_id: run.id.clone(),
            project: run.project.to_string_lossy().into_owned(),
            number: run.number,
            status,
            created_ms: run.created_ms,
            model: run.model.clone(),
            effort: run.effort.clone(),
            role: run.role.clone().unwrap_or_else(|| "assistant".to_owned()),
            team_run_id: run.team_run_id.clone(),
            totals,
        }
    }
}

pub(crate) fn merge_totals<'a>(summaries: impl IntoIterator<Item = &'a RunSummary>) -> UsageTotals {
    let mut totals = UsageTotals::default();
    for summary in summaries {
        totals.merge(&summary.totals);
    }
    totals
}

/// CSV cells are always quoted; formula-like text is prefixed with an
/// apostrophe so spreadsheets treat untrusted trace metadata as text.
pub(crate) fn csv_cell(value: &str) -> String {
    let first_non_space = value
        .trim_start_matches([' ', '\t', '\r', '\n'])
        .chars()
        .next();
    let formula_like = matches!(first_non_space, Some('=' | '+' | '-' | '@' | '\t' | '\r'));
    let protected = if formula_like {
        format!("'{value}")
    } else {
        value.to_owned()
    };
    format!("\"{}\"", protected.replace('"', "\"\""))
}

pub(crate) fn csv_row<'a>(cells: impl IntoIterator<Item = &'a str>) -> String {
    cells
        .into_iter()
        .map(csv_cell)
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prices::Rate;
    use crate::run_store::RunStatus;
    use clap::Parser;
    use serde_json::json;

    fn run(id: &str, created_ms: u64) -> RunRecord {
        let mut run = RunRecord::pending(
            Path::new("/project"),
            "",
            "model",
            "https://example.test/v1",
            "medium",
        );
        run.id = id.to_owned();
        run.created_ms = created_ms;
        run.updated_ms = created_ms;
        run.status = RunStatus::Completed;
        run
    }

    #[test]
    fn month_and_week_ranges_use_local_calendar_boundaries() {
        let (start, end) = month_window("2026-11").unwrap();
        let (year, month, day, _) = local_date(start).unwrap();
        assert_eq!((year, month, day), (2026, 11, 1));
        let (year, month, day, _) = local_date(end).unwrap();
        assert_eq!((year, month, day), (2026, 12, 1));

        // A Thursday in November; its ISO week began on Monday.
        let now = start + 4 * DAY_MS + 15 * 60 * 60 * 1_000;
        let filter = UsageFilter::new(Some(UsageRange::Week), None, None, now).unwrap();
        let (week_start, _) = filter.bounds().unwrap().unwrap();
        let (year, month, day, _) = local_date(week_start).unwrap();
        assert_eq!((year, month, day), (2026, 11, 2));
    }

    #[test]
    fn invalid_month_and_conflicting_ranges_are_rejected() {
        assert!(month_window("2026-13").is_err());
        assert!(month_window("26-11").is_err());
        assert!(UsageFilter::new(Some(UsageRange::Day), Some("2026-11".into()), None, 0).is_err());
    }

    #[test]
    fn selection_sorts_newest_and_reports_truncation() {
        let runs = vec![run("older", 1), run("newer", 2)];
        let filter = UsageFilter::new(None, None, Some(1), 2).unwrap();
        let (selected, truncated) = select_runs(&runs, None, false, &filter).unwrap();
        assert_eq!(selected[0].id, "newer");
        assert!(truncated);
    }

    #[test]
    fn totals_read_traces_and_recompute_when_saved_cost_is_missing() {
        let run = run("r1", 1);
        let prices = vec![Entry {
            endpoint: run.endpoint.clone(),
            model: run.model.clone(),
            rate: Rate {
                input_per_million: 1.0,
                cached_per_million: 0.5,
                output_per_million: 2.0,
            },
            source: Default::default(),
            updated_at_ms: 0,
        }];
        let rows = vec![
            json!({"event":"request_end","data":{"turn":0,"returned_model":"model","usage":{"prompt_tokens":10,"prompt_tokens_details":{"cached_tokens":4},"completion_tokens":5}}}),
        ];
        let totals = totals_for_run(&run, &rows, &prices);
        assert_eq!(totals.calls, 1);
        assert_eq!(totals.prompt_tokens, 10);
        assert_eq!(totals.cached_prompt_tokens, 4);
        assert_eq!(totals.completion_tokens, 5);
        assert_eq!(totals.priced_calls, 1);
        assert!(totals.cost_complete);
        assert!((totals.estimated_usd - 0.000018).abs() < f64::EPSILON);
    }

    #[test]
    fn csv_escapes_quotes_and_spreadsheet_formulas() {
        assert_eq!(csv_cell("=SUM(A1:A2)"), "\"'=SUM(A1:A2)\"");
        assert_eq!(csv_cell("a,\"b\""), "\"a,\"\"b\"\"\"");
    }

    #[test]
    fn cli_accepts_usage_filters_after_subcommands_and_safe_csv_flags() {
        let parsed = crate::cli::Cli::try_parse_from([
            "harness", "usage", "show", "--range", "week", "--limit", "17",
        ])
        .unwrap();
        let Some(crate::cli::Command::Usage {
            range,
            limit,
            action,
            ..
        }) = parsed.command
        else {
            panic!("expected usage command");
        };
        assert_eq!(range, Some(UsageRange::Week));
        assert_eq!(limit, Some(17));
        assert!(matches!(action, Some(crate::cli::Usage::Show)));

        let csv = crate::cli::Cli::try_parse_from([
            "harness",
            "usage",
            "--month",
            "2026-11",
            "csv",
            "--out",
            "usage.csv",
            "--force",
        ])
        .unwrap();
        assert!(matches!(
            csv.command,
            Some(crate::cli::Command::Usage {
                action: Some(crate::cli::Usage::Csv { force: true, .. }),
                ..
            })
        ));
        assert!(crate::cli::Cli::try_parse_from(["harness", "usage", "csv", "--force"]).is_err());
    }
}
