//! What Kestrel has used and cost on this computer, over all sessions and projects.
//!
//! Each request to a model adds a line to a file of its month in the user's own data folder. Nothing
//! of it is sent anywhere. The lines hold numbers, the model, and the folder of the project.

use crate::config::usd;
use crate::llm::types::TokenUsage;
use crate::policy::visible;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Files of older months are removed.
const MONTHS_KEPT: i64 = 13;
/// What a report can go back.
pub const MOST_DAYS: u32 = 366;

/// How often a model was asked, and what that took.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Amount {
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// The part of the input that came from the provider's cache.
    #[serde(default)]
    pub cached_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
    /// By list prices. 0 for what is free, and for models whose price Kestrel does not know.
    pub cost_usd: f64,
}

impl Amount {
    pub(crate) fn of(usage: &TokenUsage, cost_usd: f64) -> Self {
        Self {
            requests: 1,
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cached_tokens: usage.cached_tokens,
            reasoning_tokens: usage.reasoning_tokens,
            cost_usd,
        }
    }

    pub(crate) fn add(&mut self, other: &Self) {
        self.requests += other.requests;
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cached_tokens += other.cached_tokens;
        self.reasoning_tokens += other.reasoning_tokens;
        self.cost_usd += other.cost_usd;
    }
}

pub(crate) type ByModel = BTreeMap<String, Amount>;

/// What subagents and tools have spent since the agent last looked.
#[derive(Debug, Default)]
pub(crate) struct Spent {
    pub tokens: TokenUsage,
    pub cost_usd: f64,
    pub by_model: ByModel,
}

/// What one reply cost, and which model gave it.
pub(crate) struct Bill {
    pub model: String,
    pub cost_usd: f64,
}

#[derive(Serialize, Deserialize)]
struct Line {
    /// In seconds since 1970.
    time: u64,
    project: String,
    session: String,
    model: String,
    #[serde(flatten)]
    amount: Amount,
}

/// The folder with these files. `None` if the user has no place for them.
pub fn default_dir() -> Option<PathBuf> {
    // Windows does not let a program say where this folder is. Only for tests, so that they do not
    // write into the log of the person who runs them.
    #[cfg(debug_assertions)]
    if let Some(dir) = std::env::var_os("KESTREL_TEST_USAGE_DIR") {
        return Some(dir.into());
    }
    Some(
        crate::config::local_data_dir()?
            .join("kestrel")
            .join("usage"),
    )
}

fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.unwrap_or_default().as_secs()
}

/// Year, month and day of a day since 1970.
fn date(day: i64) -> (i64, i64, i64) {
    // Counts from 1 March of the year 0, so that a leap day is the last one of its year.
    let days = day + 719_468;
    let era = days.div_euclid(146_097);
    let of_era = days.rem_euclid(146_097);
    let year = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let month = (5 * of_year + 2) / 153;
    let day = of_year - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    (year + era * 400 + i64::from(month <= 2), month, day)
}

fn month_of(time: u64) -> i64 {
    let (year, month, _) = date((time / 86_400) as i64);
    year * 12 + month - 1
}

fn file_of(month: i64) -> String {
    format!(
        "{:04}-{:02}.jsonl",
        month.div_euclid(12),
        month.rem_euclid(12) + 1
    )
}

/// The day since 1970 in the user's own time zone.
#[cfg(unix)]
fn local_day(time: u64) -> i64 {
    let mut parts: libc::tm = unsafe { std::mem::zeroed() };
    let seconds = time as libc::time_t;
    // SAFETY: both point to memory of ours that lives until the end of the call. `tm` may be all
    // zeros.
    let is_known = unsafe { !libc::localtime_r(&seconds, &mut parts).is_null() };
    let offset = if is_known { parts.tm_gmtoff } else { 0 };
    (time as i64 + offset as i64).div_euclid(86_400)
}

/// The day since 1970 in the user's own time zone.
#[cfg(windows)]
fn local_day(time: u64) -> i64 {
    #[link(name = "kernel32")]
    extern "system" {
        fn FileTimeToLocalFileTime(utc: *const [u32; 2], local: *mut [u32; 2]) -> i32;
    }
    /// From 1601 to 1970, in seconds.
    const START: u64 = 11_644_473_600;
    let ticks = (time + START) * 10_000_000;
    let utc = [ticks as u32, (ticks >> 32) as u32];
    let mut local = utc;
    // SAFETY: both point to a time in memory of ours, which has two numbers of 32 bits.
    if unsafe { FileTimeToLocalFileTime(&utc, &mut local) } == 0 {
        local = utc;
    }
    let ticks = u64::from(local[0]) | u64::from(local[1]) << 32;
    (ticks / 10_000_000) as i64 / 86_400 - (START / 86_400) as i64
}

#[cfg(not(any(unix, windows)))]
fn local_day(time: u64) -> i64 {
    (time / 86_400) as i64
}

/// Adds what was used just now. Nothing depends on it, so a failure is no reason to stop.
pub(crate) fn note(dir: &Path, project: &Path, session: &str, used: &ByModel) -> Result<()> {
    note_at(dir, project, session, used, now())
}

fn note_at(dir: &Path, project: &Path, session: &str, used: &ByModel, time: u64) -> Result<()> {
    let mut text = String::new();
    // Answers from Kestrel itself are for tests.
    let real = used
        .iter()
        .filter(|(model, _)| !model.starts_with("mock://"));
    for (model, amount) in real {
        let line = Line {
            time,
            project: project.display().to_string(),
            session: session.into(),
            model: model.clone(),
            amount: *amount,
        };
        text.push_str(&serde_json::to_string(&line)?);
        text.push('\n');
    }
    if text.is_empty() {
        return Ok(());
    }
    let month = month_of(time);
    let path = dir.join(file_of(month));
    let mut options = std::fs::OpenOptions::new();
    options.append(true);
    let mut file = match options.open(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            builder.create(dir)?;
            remove_old(dir, month);
            options.create(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            options.open(&path)?
        }
        other => other?,
    };
    // In one piece, as another Kestrel may write at the same time.
    file.write_all(text.as_bytes())?;
    Ok(())
}

fn remove_old(dir: &Path, month: i64) {
    let oldest = file_of(month - MONTHS_KEPT + 1);
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_ours = name.len() == oldest.len()
            && name.ends_with(".jsonl")
            && name.as_bytes()[..7]
                .iter()
                .all(|b| b.is_ascii_digit() || *b == b'-');
        if is_ours && name < oldest {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// What a model, a project or a day has used.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct UsageRow {
    pub name: String,
    #[serde(flatten)]
    pub amount: Amount,
}

/// What Kestrel has used in the last days. The most expensive comes first, and the last day.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[non_exhaustive]
pub struct UsageReport {
    /// How many days it covers, with today.
    pub days: u32,
    /// The project, if it is only about one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<PathBuf>,
    pub sessions: usize,
    pub total: Amount,
    pub by_model: Vec<UsageRow>,
    pub by_project: Vec<UsageRow>,
    pub by_day: Vec<UsageRow>,
}

/// Adds up what was used in the last `days`, in all projects or in one.
pub fn report(dir: &Path, days: u32, project: Option<&Path>) -> Result<UsageReport> {
    report_at(dir, days, project, now())
}

fn report_at(dir: &Path, days: u32, project: Option<&Path>, now: u64) -> Result<UsageReport> {
    let days = days.clamp(1, MOST_DAYS);
    let first = local_day(now) - i64::from(days) + 1;
    let own = project.map(|path| path.display().to_string());
    let mut report = UsageReport {
        days,
        project: project.map(Path::to_path_buf),
        ..Default::default()
    };
    let mut sessions = HashSet::new();
    let (mut models, mut projects) = (ByModel::new(), ByModel::new());
    let mut by_day: BTreeMap<i64, Amount> = BTreeMap::new();
    // A day earlier, as the months of the files are those of Greenwich.
    let start = now.saturating_sub(u64::from(days + 1) * 86_400);
    for month in month_of(start)..=month_of(now) {
        let path = dir.join(file_of(month));
        let text = match std::fs::read(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            other => other.with_context(|| format!("failed reading {}", path.display()))?,
        };
        // A line can be cut off if the computer stopped while it was written.
        let lines = text.split(|b| *b == b'\n');
        for line in lines.filter_map(|line| serde_json::from_slice::<Line>(line).ok()) {
            let day = local_day(line.time);
            if day < first || own.as_ref().is_some_and(|own| *own != line.project) {
                continue;
            }
            report.total.add(&line.amount);
            models.entry(line.model).or_default().add(&line.amount);
            projects.entry(line.project).or_default().add(&line.amount);
            by_day.entry(day).or_default().add(&line.amount);
            sessions.insert(line.session);
        }
    }
    let sorted = |all: ByModel| {
        let rows = all
            .into_iter()
            .map(|(name, amount)| UsageRow { name, amount });
        let mut rows: Vec<_> = rows.collect();
        rows.sort_by(|a, b| {
            let cost = b.amount.cost_usd.total_cmp(&a.amount.cost_usd);
            cost.then(b.amount.input_tokens.cmp(&a.amount.input_tokens))
        });
        rows
    };
    report.sessions = sessions.len();
    report.by_model = sorted(models);
    report.by_project = sorted(projects);
    let last_first = by_day.into_iter().rev().map(|(day, amount)| {
        let (year, month, day) = date(day);
        let name = format!("{year:04}-{month:02}-{day:02}");
        UsageRow { name, amount }
    });
    report.by_day = last_first.collect();
    Ok(report)
}

/// `1234567` as `1.2M`.
fn short(tokens: u64) -> String {
    match tokens {
        0..=999 => tokens.to_string(),
        1_000..=999_949 => format!("{:.1}k", tokens as f64 / 1e3),
        _ => format!("{:.1}M", tokens as f64 / 1e6),
    }
}

impl UsageReport {
    /// The report as a text, for a terminal.
    pub fn text(&self) -> String {
        let time = match self.days {
            1 => "today".to_string(),
            days => format!("in the last {days} days"),
        };
        let place = if self.project.is_some() {
            " in this project"
        } else {
            ""
        };
        if self.total.requests == 0 {
            return format!("Kestrel has used no model{place} {time}, as far as it has noted.");
        }
        let count = |n: u64, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
        let mut text = format!(
            "{}{place} {time}: {}, {}\n",
            cost(&self.total),
            count(self.sessions as u64, "session"),
            count(self.total.requests, "request")
        );
        let mut tables = vec![("Model", &self.by_model)];
        if self.project.is_none() {
            tables.push(("Project", &self.by_project));
        }
        tables.push(("Day", &self.by_day));
        for (title, rows) in tables {
            text.push('\n');
            text.push_str(&table(title, rows));
        }
        let is_free = |row: &UsageRow| row.amount.cost_usd <= 0.0;
        text.push_str("\nCosts are estimates by list prices.");
        if self.by_model.iter().any(is_free) {
            text.push_str(" \"-\" is free, or has a price that Kestrel does not know.");
        }
        text
    }
}

fn cost(amount: &Amount) -> String {
    match amount.cost_usd > 0.0 {
        true => usd(amount.cost_usd),
        false => "-".into(),
    }
}

fn table(title: &str, rows: &[UsageRow]) -> String {
    const MOST_ROWS: usize = 15;
    const WIDTH: usize = 34;
    // The end of a path says more than its start.
    let name = |name: &str| {
        let name = visible(name).replace(['\n', '\t'], " ");
        let length = name.chars().count();
        match length > WIDTH {
            true => format!(
                "…{}",
                name.chars().skip(length - WIDTH + 1).collect::<String>()
            ),
            false => name,
        }
    };
    let mut text = format!(
        "{title:<WIDTH$} {:>8} {:>7} {:>7} {:>7} {:>9}\n",
        "requests", "input", "cached", "output", "cost"
    );
    for row in rows.iter().take(MOST_ROWS) {
        let amount = &row.amount;
        text.push_str(&format!(
            "{:<WIDTH$} {:>8} {:>7} {:>7} {:>7} {:>9}\n",
            name(&row.name),
            amount.requests,
            short(amount.input_tokens),
            short(amount.cached_tokens),
            short(amount.output_tokens),
            cost(amount)
        ));
    }
    if rows.len() > MOST_ROWS {
        text.push_str(&format!("… and {} more\n", rows.len() - MOST_ROWS));
    }
    text
}

/// For `/usage`, with a number of days or nothing.
pub(crate) fn command(arg: &str) -> Result<String> {
    let days = match arg.trim() {
        "" => 30,
        "today" => 1,
        number => number
            .parse()
            .ok()
            .filter(|days| (1..=MOST_DAYS).contains(days))
            .with_context(|| format!("Usage: /usage, or /usage <days>, up to {MOST_DAYS}"))?,
    };
    let dir = default_dir().context("there is no folder for local data")?;
    Ok(report(&dir, days, None)?.text())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 86_400;
    /// 15 January 2027, at noon in Greenwich.
    const NOW: u64 = 1_800_014_400;

    fn used(model: &str, cost_usd: f64) -> ByModel {
        let tokens = TokenUsage {
            input_tokens: 1000,
            output_tokens: 100,
            ..Default::default()
        };
        ByModel::from([(model.to_string(), Amount::of(&tokens, cost_usd))])
    }

    #[test]
    fn days_have_the_right_date() {
        assert_eq!(date(0), (1970, 1, 1));
        assert_eq!(date(-1), (1969, 12, 31));
        assert_eq!(date(11_016), (2000, 2, 29));
        assert_eq!(date((NOW / DAY) as i64), (2027, 1, 15));
        assert_eq!(file_of(month_of(NOW)), "2027-01.jsonl");
        assert_eq!(file_of(month_of(NOW) - 1), "2026-12.jsonl");
        assert!((local_day(NOW) - (NOW / DAY) as i64).abs() <= 1);
    }

    #[test]
    fn a_report_adds_up_what_was_used() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().join("usage");
        let (a, b) = (Path::new("/work/a"), Path::new("/work/b"));
        note_at(&dir, a, "one", &used("x/big", 2.0), NOW).unwrap();
        note_at(&dir, a, "one", &used("x/big", 1.0), NOW - DAY).unwrap();
        note_at(&dir, b, "two", &used("y/free", 0.0), NOW - 20 * DAY).unwrap();
        note_at(&dir, b, "three", &used("x/big", 9.0), NOW - 40 * DAY).unwrap();
        // One that was cut off.
        let path = dir.join("2027-01.jsonl");
        let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(b"{\"time\":18").unwrap();

        let month = report_at(&dir, 30, None, NOW).unwrap();
        assert_eq!((month.sessions, month.total.requests), (2, 3));
        assert_eq!(
            (month.total.cost_usd, month.total.input_tokens),
            (3.0, 3000)
        );
        let names = |rows: &[UsageRow]| rows.iter().map(|r| r.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&month.by_model), ["x/big", "y/free"]);
        assert_eq!(names(&month.by_project), ["/work/a", "/work/b"]);
        assert_eq!(month.by_day.len(), 3);
        assert!(month.by_day[0].name > month.by_day[1].name);
        let text = month.text();
        for part in [
            "$3.00 in the last 30 days: 2 sessions, 3 requests",
            "2.0k",
            "\"-\" is free",
        ] {
            assert!(text.contains(part), "{text}");
        }
        assert!(text
            .lines()
            .skip(1)
            .filter(|l| !l.starts_with("Costs"))
            .all(|l| l.len() < 80));

        assert_eq!(report_at(&dir, 1, None, NOW).unwrap().total.cost_usd, 2.0);
        assert_eq!(report_at(&dir, 60, None, NOW).unwrap().total.cost_usd, 12.0);
        let one = report_at(&dir, 30, Some(b), NOW).unwrap();
        assert_eq!((one.sessions, one.total.cost_usd), (1, 0.0));
        let none = report_at(&dir.join("other"), 30, None, NOW).unwrap();
        assert!(none.text().contains("no model"));
    }

    #[test]
    fn old_months_are_removed_and_other_files_stay() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "2025-12.jsonl",
            "2026-01.jsonl",
            "notes.jsonl",
            "2020-01.txt",
        ] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        note_at(dir.path(), Path::new("/a"), "s", &used("m", 1.0), NOW).unwrap();
        let there = |name: &str| dir.path().join(name).exists();
        assert!(!there("2025-12.jsonl") && there("2026-01.jsonl") && there("2027-01.jsonl"));
        assert!(there("notes.jsonl") && there("2020-01.txt"));
    }
}
