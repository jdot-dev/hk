//! Read-only Hermes cron source: scheduled jobs plus recent execution records.
//!
//! Jobs come from `<hermes_home>/cron/jobs.json`. When `<hermes_home>/cron/executions.db` exists,
//! the most recent execution rows are read through the `sqlite3` CLI in read-only JSON mode via
//! the injected [`CommandRunner`]; nothing is ever written.
use crate::{
    CommandRunner, FleetItem, ItemState, SourceError, SourceKind, SourceSnapshot,
    backend::checked_run, util,
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

/// Read-only query for the newest execution rows.
/// Newest finished execution per job (window function, sqlite >= 3.25), so a daily job is not
/// crowded out by a five-minute one. Unfinished rows sort last; job `state` covers running.
pub const EXECUTIONS_QUERY: &str = "SELECT job_id, status, error, finished_at FROM \
     (SELECT job_id, status, error, finished_at, ROW_NUMBER() OVER \
     (PARTITION BY job_id ORDER BY finished_at IS NULL, finished_at DESC) AS rn FROM executions) \
     WHERE rn = 1 LIMIT 1000";
/// Default sqlite3 program name.
pub const DEFAULT_SQLITE_PROGRAM: &str = "sqlite3";
/// Default deadline for the sqlite3 query.
pub const DEFAULT_TIMEOUT_SECS: u64 = 5;
/// Longest error text carried into a row's detail or attention.
const ERROR_LIMIT: usize = 160;
/// A missed `next_run_at` older than this is shown as overdue.
pub const OVERDUE_GRACE_MS: u64 = 10 * 60 * 1000;

/// Source kind used for cron rows.
pub const CRON_SOURCE: SourceKind = SourceKind::Cron;

/// Typed failures of the cron source.
#[derive(Debug, thiserror::Error)]
pub enum CronError {
    /// `jobs.json` could not be read.
    #[error("cron jobs.json unreadable: {0}")]
    Io(#[from] io::Error),
    /// `jobs.json` was not a JSON array or an object with a `jobs` array.
    #[error("cron jobs.json is not a job list")]
    Decode,
    /// The executions query failed.
    #[error("cron executions unavailable: {0}")]
    Executions(#[from] SourceError),
    /// The executions database path is not valid UTF-8.
    #[error("cron executions path is not UTF-8")]
    Path,
}

/// One row of `executions.db`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronExecution {
    /// Job identifier the execution belongs to.
    pub job_id: String,
    /// Raw execution status (for example `ok`, `error`, `running`).
    pub status: String,
    /// Error text, if any.
    pub error: Option<String>,
    /// Finish time in epoch milliseconds, or zero if unknown.
    pub finished_ms: u64,
}

/// A scheduled Hermes job with its newest known execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronJob {
    /// Stable job identifier.
    pub id: String,
    /// Hermes profile explicitly selected by this scheduled job.
    pub profile: Option<String>,
    /// Display name (falls back to the id).
    pub name: String,
    /// Human-readable schedule.
    pub schedule_display: String,
    /// Whether the scheduler will run the job.
    pub enabled: bool,
    /// Last status recorded in `jobs.json`.
    pub last_status: Option<String>,
    /// Scheduler state recorded in `jobs.json` (for example `scheduled`, `paused`, `running`).
    pub state: Option<String>,
    /// Last error recorded in `jobs.json`.
    pub last_error: Option<String>,
    /// Last run time in epoch milliseconds, or zero.
    pub last_run_ms: u64,
    /// Next run time in epoch milliseconds, or zero.
    pub next_run_ms: u64,
    /// Newest execution row for this job, if the database was readable.
    pub last_execution: Option<CronExecution>,
}

impl CronJob {
    /// Effective last status: the newest execution wins over the `jobs.json` field.
    pub fn effective_status(&self) -> Option<&str> {
        self.last_execution
            .as_ref()
            .map(|e| e.status.as_str())
            .filter(|s| !s.is_empty())
            .or(self.last_status.as_deref())
    }

    /// Effective error text from the newest execution or `jobs.json`.
    pub fn effective_error(&self) -> Option<&str> {
        self.last_execution
            .as_ref()
            .and_then(|e| e.error.as_deref())
            .or(self.last_error.as_deref())
            .filter(|s| !s.trim().is_empty())
    }

    /// Fleet state inferred from status, scheduler state and enablement.
    pub fn item_state(&self) -> ItemState {
        let status = self.effective_status().map(str::to_ascii_lowercase);
        let state = self.state.as_deref().map(str::to_ascii_lowercase);
        if is_running(status.as_deref()) || is_running(state.as_deref()) {
            ItemState::Running
        } else if is_error(status.as_deref()) || is_error(state.as_deref()) {
            ItemState::Failed
        } else if self.enabled {
            ItemState::Waiting
        } else {
            ItemState::Cancelled
        }
    }

    /// Convert to a fleet row keyed `cron:{id}` without an overdue check.
    pub fn to_item(&self) -> FleetItem {
        self.to_item_at(0)
    }

    /// Convert to a fleet row keyed `cron:{id}`; a nonzero `now` marks a missed next run.
    pub fn to_item_at(&self, now: u64) -> FleetItem {
        let mut item = util::row(format!("cron:{}", self.id), CRON_SOURCE, self.name.clone());
        item.origin.profile.clone_from(&self.profile);
        item.state = self.item_state();
        let updated = self
            .last_execution
            .as_ref()
            .map(|e| e.finished_ms)
            .filter(|ms| *ms > 0)
            .unwrap_or(self.last_run_ms);
        item.updated_ms = updated;
        let schedule = if self.schedule_display.is_empty() {
            "unscheduled"
        } else {
            &self.schedule_display
        };
        let mut detail = format!("cron {schedule}");
        if !self.enabled {
            detail.push_str(" (disabled)");
        }
        if let Some(profile) = &self.profile {
            detail.push_str(" · profile ");
            detail.push_str(&util::clip(util::line(profile), 40));
        }
        if self.enabled && self.next_run_ms > 0 {
            detail.push_str(" · next ");
            detail.push_str(&utc_minute(self.next_run_ms));
            if now > self.next_run_ms.saturating_add(OVERDUE_GRACE_MS)
                && item.state != ItemState::Running
            {
                detail.push_str(" (overdue)");
            }
        }
        match self.effective_status() {
            Some(status) => {
                detail.push_str(" · last ");
                detail.push_str(status);
            }
            None => detail.push_str(" · never run"),
        }
        if let Some(error) = self.effective_error() {
            detail.push_str(": ");
            detail.push_str(&safe_error(error));
        }
        item.detail = util::line(&detail);
        if item.state == ItemState::Failed {
            item.attention = Some(
                self.effective_error()
                    .map(safe_error)
                    .unwrap_or_else(|| "last cron run failed".into()),
            );
        }
        item
    }
}

/// Epoch milliseconds as `YYYY-MM-DD HH:MMZ` (UTC), or `unknown` when out of range.
fn utc_minute(ms: u64) -> String {
    i64::try_from(ms)
        .ok()
        .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
        .map(|t| t.strftime("%Y-%m-%d %H:%MZ").to_string())
        .unwrap_or_else(|| "unknown".into())
}

/// Error text safe to display: one line, no response body, credential-like words masked, clipped.
///
/// Anything from the first `{`, `<` or `[` on is treated as a payload and dropped, because
/// provider error bodies can echo request content or credentials.
pub fn safe_error(raw: &str) -> String {
    let flat = util::line(raw);
    let head = flat
        .split(['{', '<', '['])
        .next()
        .unwrap_or_default()
        .trim_end_matches([':', ' ', '-', '=']);
    let mut out = Vec::new();
    let mut mask_next = false;
    for word in head.split_whitespace() {
        let lower = word.to_ascii_lowercase();
        if mask_next || secret_like(word, &lower) {
            out.push("[redacted]".to_owned());
        } else {
            out.push(word.to_owned());
        }
        mask_next = matches!(
            lower.trim_end_matches(':'),
            "bearer" | "authorization" | "token" | "password" | "apikey" | "api-key" | "x-api-key"
        );
    }
    let text = out.join(" ");
    if text.is_empty() {
        "error details withheld".into()
    } else {
        util::clip(text, ERROR_LIMIT)
    }
}

fn secret_like(word: &str, lower: &str) -> bool {
    const PREFIXES: [&str; 9] = [
        "sk-",
        "sk_",
        "ghp_",
        "gho_",
        "github_pat_",
        "xox",
        "glpat-",
        "hf_",
        "eyj",
    ];
    const ASSIGNS: [&str; 6] = ["key=", "token=", "secret=", "password=", "auth=", "sig="];
    let bare = lower.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    if lower.contains("://") {
        return true;
    }
    if PREFIXES.iter().any(|p| bare.starts_with(p)) || ASSIGNS.iter().any(|a| lower.contains(a)) {
        return true;
    }
    // Long opaque runs of letters and digits (API keys, hashes, JWT segments).
    let core: Vec<char> = word
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | '+' | '='))
        .collect();
    core.len() >= 24
        && core.iter().any(char::is_ascii_digit)
        && core.iter().any(char::is_ascii_alphabetic)
        && !word.contains("://")
        && word.matches('/').count() < 2
}

fn is_running(s: Option<&str>) -> bool {
    matches!(s, Some("running" | "in_progress" | "started"))
}
fn is_error(s: Option<&str>) -> bool {
    matches!(
        s,
        Some("error" | "failed" | "failure" | "timeout" | "timed_out" | "crashed")
    )
}

/// Parse `jobs.json` bytes; returns jobs plus the count of malformed entries skipped.
///
/// Accepts a bare array or `{"jobs": [...]}`. Only a valid empty array confirms zero jobs.
pub fn parse_jobs(bytes: &[u8]) -> Result<(Vec<CronJob>, u32), CronError> {
    let root: Value = serde_json::from_slice(bytes).map_err(|_| CronError::Decode)?;
    let list = match root {
        Value::Array(v) => v,
        Value::Object(mut o) => match o.remove("jobs") {
            Some(Value::Array(v)) => v,
            _ => return Err(CronError::Decode),
        },
        _ => return Err(CronError::Decode),
    };
    let mut skipped = 0u32;
    let mut jobs = Vec::with_capacity(list.len());
    for value in &list {
        match parse_job(value) {
            Some(job) => jobs.push(job),
            None => skipped = skipped.saturating_add(1),
        }
    }
    Ok((jobs, skipped))
}

fn parse_job(v: &Value) -> Option<CronJob> {
    let obj = v.as_object()?;
    let id = match obj.get("id")? {
        Value::String(s) if !s.trim().is_empty() => s.trim().to_owned(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    let text = |key: &str| {
        obj.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let schedule_display = text("schedule_display")
        .or_else(|| text("schedule"))
        .or_else(|| {
            let s = obj.get("schedule")?;
            ["display", "expr", "cron", "value"]
                .iter()
                .find_map(|k| s.get(*k).and_then(Value::as_str).map(str::to_owned))
        })
        .unwrap_or_default();
    let state = text("state");
    let enabled = obj
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(!matches!(state.as_deref(), Some("paused" | "disabled")));
    Some(CronJob {
        profile: text("profile"),
        name: text("name").unwrap_or_else(|| id.clone()),
        id,
        schedule_display: util::line(&schedule_display),
        enabled,
        last_status: text("last_status"),
        state,
        last_error: text("last_error"),
        last_run_ms: obj.get("last_run_at").map(epoch_ms).unwrap_or(0),
        next_run_ms: obj.get("next_run_at").map(epoch_ms).unwrap_or(0),
        last_execution: None,
    })
}

/// Parse sqlite3 `-json` output; empty output means no rows. Returns rows plus skipped count.
pub fn parse_executions(bytes: &[u8]) -> Result<(Vec<CronExecution>, u32), CronError> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok((vec![], 0));
    }
    let rows = util::json_array(bytes)?;
    let mut skipped = 0u32;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let job_id = match row.get("job_id") {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => {
                skipped = skipped.saturating_add(1);
                continue;
            }
        };
        out.push(CronExecution {
            job_id,
            status: util::string(row, "status").trim().to_owned(),
            error: row
                .get("error")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned),
            finished_ms: row.get("finished_at").map(epoch_ms).unwrap_or(0),
        });
    }
    Ok((out, skipped))
}

/// Attach each job's newest execution (rows may arrive in any order).
pub fn attach_executions(jobs: &mut [CronJob], executions: &[CronExecution]) {
    let mut newest: BTreeMap<&str, &CronExecution> = BTreeMap::new();
    for e in executions {
        let slot = newest.entry(e.job_id.as_str()).or_insert(e);
        if e.finished_ms > slot.finished_ms {
            *slot = e;
        }
    }
    for job in jobs {
        if let Some(e) = newest.get(job.id.as_str()) {
            job.last_execution = Some((*e).clone());
        }
    }
}

/// ISO-8601 strings, numeric strings, or epoch seconds/milliseconds to epoch milliseconds.
fn epoch_ms(v: &Value) -> u64 {
    fn number(n: f64) -> u64 {
        if !n.is_finite() || n <= 0.0 {
            return 0;
        }
        // Values below 1e12 are epoch seconds (1e12 ms is September 2001).
        let ms = if n < 1e12 { n * 1000.0 } else { n };
        if ms >= u64::MAX as f64 { 0 } else { ms as u64 }
    }
    match v {
        Value::Number(n) => n.as_f64().map(number).unwrap_or(0),
        Value::String(s) => {
            let s = s.trim();
            if let Ok(n) = s.parse::<f64>() {
                return number(n);
            }
            // sqlite's default "YYYY-MM-DD HH:MM:SS" form is normalized to ISO-8601 UTC.
            let iso = if s.len() == 19 && s.as_bytes().get(10) == Some(&b' ') {
                format!("{}T{}Z", &s[..10], &s[11..])
            } else {
                s.to_owned()
            };
            hsk_hermes::time::iso_to_millis(&iso)
                .ok()
                .and_then(|n| u64::try_from(n).ok())
                .unwrap_or(0)
        }
        _ => 0,
    }
}

/// Cron reader with a cached snapshot; a failed refresh retains the last good jobs.
#[derive(Debug, Clone)]
pub struct CronReader {
    /// sqlite3 program used for the executions query.
    pub sqlite_program: String,
    /// Deadline in seconds for the executions query.
    pub timeout_secs: u64,
    jobs: Vec<CronJob>,
    snapshot: SourceSnapshot,
}

impl Default for CronReader {
    fn default() -> Self {
        Self {
            sqlite_program: DEFAULT_SQLITE_PROGRAM.into(),
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            jobs: vec![],
            snapshot: SourceSnapshot::default(),
        }
    }
}

impl CronReader {
    /// Reader using the default `sqlite3` program and deadline.
    pub fn new() -> Self {
        Self::default()
    }
    /// Cached fleet rows without I/O.
    pub fn items(&self) -> &[FleetItem] {
        &self.snapshot.items
    }
    /// Cached typed jobs without I/O.
    pub fn jobs(&self) -> &[CronJob] {
        &self.jobs
    }

    /// Re-read jobs and executions beneath `hermes_home`.
    ///
    /// A valid empty job list yields zero rows. Missing, unreadable or malformed job data
    /// retains the previous rows and sets `error`. A failed executions query keeps
    /// the freshly read jobs (without execution data) and sets `error`.
    pub fn refresh(
        &mut self,
        runner: &dyn CommandRunner,
        hermes_home: &Path,
        now: u64,
    ) -> SourceSnapshot {
        self.refresh_with_policy(runner, hermes_home, &crate::Visibility::default(), now)
    }

    /// Refresh using the configured Hermes home and public visibility policy.
    pub fn refresh_visible(
        &mut self,
        runner: &dyn CommandRunner,
        config: &crate::SourcesConfig,
        now: u64,
    ) -> SourceSnapshot {
        self.refresh_with_policy(
            runner,
            &config.hermes_home,
            &crate::Visibility::new(config),
            now,
        )
    }

    fn refresh_with_policy(
        &mut self,
        runner: &dyn CommandRunner,
        hermes_home: &Path,
        policy: &crate::Visibility,
        now: u64,
    ) -> SourceSnapshot {
        // A tightened policy also applies when this refresh has to serve a stale cache.
        let visible = |job: &CronJob| {
            !policy.is_private(&job.id)
                && job
                    .profile
                    .as_deref()
                    .is_none_or(|name| policy.allows_profile(name))
        };
        self.jobs.retain(visible);
        policy.retain(&mut self.snapshot.items);
        let dir = hermes_home.join("cron");
        let (mut jobs, mut skipped) = match read_jobs(&dir.join("jobs.json")) {
            Ok(parsed) => parsed,
            Err(e) => {
                self.snapshot.failed(e, now);
                return self.snapshot.clone();
            }
        };
        jobs.retain(visible);
        let mut error = None;
        let db = dir.join("executions.db");
        if !jobs.is_empty() && db.is_file() {
            match self.query_executions(runner, &db) {
                Ok((rows, bad)) => {
                    skipped = skipped.saturating_add(bad);
                    attach_executions(&mut jobs, &rows);
                }
                Err(e) => error = Some(e.to_string()),
            }
        }
        self.snapshot = SourceSnapshot {
            items: jobs.iter().map(|j| j.to_item_at(now)).collect(),
            skipped,
            error,
            fetched_ms: now,
        };
        self.jobs = jobs;
        self.snapshot.clone()
    }

    fn query_executions(
        &self,
        runner: &dyn CommandRunner,
        db: &Path,
    ) -> Result<(Vec<CronExecution>, u32), CronError> {
        let db = option_safe(db);
        let db = db.to_str().ok_or(CronError::Path)?;
        let args = [
            "-readonly",
            "-json",
            "-cmd",
            ".timeout 2000",
            db,
            EXECUTIONS_QUERY,
        ];
        let bytes = checked_run(runner, &self.sqlite_program, &args, self.timeout_secs)?;
        parse_executions(&bytes)
    }
}

fn read_jobs(path: &Path) -> Result<(Vec<CronJob>, u32), CronError> {
    parse_jobs(&fs::read(path)?)
}

/// A relative path beginning with '-' would be parsed by sqlite3 as an option.
fn option_safe(path: &Path) -> PathBuf {
    if path.as_os_str().as_encoded_bytes().first() == Some(&b'-') {
        Path::new(".").join(path)
    } else {
        path.to_path_buf()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CommandOutput, FakeCommandRunner, RealCommandRunner};
    use std::process::Command;

    const JOBS: &str = r#"{"jobs": [
        {"id": "a1", "name": "Nightly digest", "schedule_display": "every day at 02:00",
         "enabled": true, "last_status": "ok", "state": "scheduled",
         "last_run_at": "2026-11-27T02:00:00Z"},
        {"id": "b2", "name": "Inbox sweep", "schedule_display": "every 30m",
         "enabled": true, "last_status": "error", "last_error": "model route\nexhausted"},
        {"id": "c3", "name": "Paused job", "schedule_display": "weekly", "enabled": false},
        {"id": "d4", "name": "Live job", "schedule_display": "every 5m", "enabled": true,
         "state": "running"},
        {"name": "no id"},
        "garbage"
    ]}"#;

    fn home_with(jobs: Option<&str>) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        fs::create_dir_all(home.path().join("cron")).unwrap();
        if let Some(j) = jobs {
            fs::write(home.path().join("cron/jobs.json"), j).unwrap();
        }
        home
    }

    fn ok(stdout: &str) -> Result<CommandOutput, SourceError> {
        Ok(CommandOutput {
            status: 0,
            stdout: stdout.as_bytes().to_vec(),
            stderr: vec![],
        })
    }

    fn by_key<'a>(items: &'a [FleetItem], key: &str) -> &'a FleetItem {
        items.iter().find(|i| i.key == key).unwrap()
    }

    #[test]
    fn public_job_rows_use_declared_profile_and_recheck_stale_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("cron");
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("jobs.json");
        std::fs::write(&path, r#"{"jobs":[
            {"id":"opaque-1","profile":"LeGaL-synthetic","name":"payload-must-stay-private","last_error":"private-fixture-error"},
            {"id":"opaque-2","profile":"shared-worker","name":"public job"},
            {"id":"opaque-3","name":"shared label"}
        ]}"#).unwrap();
        let mut config = crate::SourcesConfig::for_home(tmp.path());
        config.hermes_home = tmp.path().into();
        let runner = crate::FakeCommandRunner::default();
        let mut reader = CronReader::new();
        let initial = reader.refresh_visible(&runner, &config, 1);
        assert_eq!(initial.items.len(), 2);
        let public = initial
            .items
            .iter()
            .find(|row| row.key == "cron:opaque-2")
            .unwrap();
        assert_eq!(public.origin.profile.as_deref(), Some("shared-worker"));
        assert!(public.origin.owner.is_none());
        assert!(!format!("{:?}", reader.jobs()).contains("must-stay-private"));
        assert!(reader.jobs().iter().all(|j| j.id != "opaque-1"));
        config.private_prefixes.push("shared".into());
        std::fs::write(&path, "{broken").unwrap();
        let stale = reader.refresh_visible(&runner, &config, 2);
        assert!(stale.error.is_some());
        assert_eq!(stale.items.len(), 1);
        assert_eq!(stale.items[0].key, "cron:opaque-3");
        assert!(stale.items[0].origin.profile.is_none());
        assert_eq!(reader.jobs().len(), 1);
    }

    #[test]
    fn jobs_json_maps_states_without_db() {
        let home = home_with(Some(JOBS));
        let runner = FakeCommandRunner::new([]);
        let mut reader = CronReader::new();
        let snap = reader.refresh(&runner, home.path(), 7);
        assert!(runner.calls().is_empty(), "no db, no sqlite call");
        assert_eq!(snap.error, None);
        assert_eq!(snap.skipped, 2);
        assert_eq!(snap.fetched_ms, 7);
        assert_eq!(snap.items.len(), 4);
        let a = by_key(&snap.items, "cron:a1");
        assert_eq!(a.title, "Nightly digest");
        assert_eq!(a.source, CRON_SOURCE);
        assert_eq!(a.state, ItemState::Waiting);
        assert_eq!(a.detail, "cron every day at 02:00 · last ok");
        assert_eq!(a.updated_ms, 1_795_744_800_000);
        let b = by_key(&snap.items, "cron:b2");
        assert_eq!(b.state, ItemState::Failed);
        assert_eq!(b.attention.as_deref(), Some("model route exhausted"));
        assert_eq!(
            b.detail,
            "cron every 30m · last error: model route exhausted"
        );
        let c = by_key(&snap.items, "cron:c3");
        assert_eq!(c.state, ItemState::Cancelled);
        assert_eq!(c.detail, "cron weekly (disabled) · never run");
        assert_eq!(by_key(&snap.items, "cron:d4").state, ItemState::Running);
        assert_eq!(reader.jobs().len(), 4);
        assert_eq!(reader.items().len(), 4);
    }

    #[test]
    fn executions_override_job_status_and_use_readonly_query() {
        let home = home_with(Some(JOBS));
        fs::write(home.path().join("cron/executions.db"), b"").unwrap();
        let rows = r#"[
            {"job_id": "a1", "status": "error", "error": "boom", "finished_at": 1764300000},
            {"job_id": "a1", "status": "ok", "error": null, "finished_at": 1764200000},
            {"job_id": "b2", "status": "ok", "error": "", "finished_at": "2026-11-28 01:00:00"},
            {"job_id": "c3", "status": "running", "error": null, "finished_at": null},
            {"status": "ok"}
        ]"#;
        let runner = FakeCommandRunner::new([ok(rows)]);
        let mut reader = CronReader::new();
        let snap = reader.refresh(&runner, home.path(), 1);
        assert_eq!(snap.error, None);
        assert_eq!(snap.skipped, 3, "two bad jobs plus one bad row");
        let calls = runner.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].program, "sqlite3");
        let db = home.path().join("cron/executions.db");
        assert_eq!(
            calls[0].args,
            [
                "-readonly",
                "-json",
                "-cmd",
                ".timeout 2000",
                db.to_str().unwrap(),
                EXECUTIONS_QUERY
            ]
        );
        let a = by_key(&snap.items, "cron:a1");
        assert_eq!(a.state, ItemState::Failed);
        assert_eq!(a.attention.as_deref(), Some("boom"));
        assert_eq!(a.updated_ms, 1_764_300_000_000);
        let b = by_key(&snap.items, "cron:b2");
        assert_eq!(b.state, ItemState::Waiting, "newer ok run clears job error");
        assert_eq!(b.updated_ms, 1_795_827_600_000);
        assert_eq!(by_key(&snap.items, "cron:c3").state, ItemState::Running);
    }

    #[test]
    fn missing_or_empty_files_are_graceful() {
        let runner = FakeCommandRunner::new([]);
        let mut reader = CronReader::new();
        // No cron directory at all.
        let bare = tempfile::tempdir().unwrap();
        let snap = reader.refresh(&runner, bare.path(), 1);
        assert!(snap.items.is_empty());
        assert!(snap.error.is_some());
        assert_eq!(snap.skipped, 0);
        for body in ["[]", r#"{"jobs":[]}"#] {
            let home = home_with(Some(body));
            let snap = reader.refresh(&runner, home.path(), 2);
            assert!(snap.items.is_empty(), "{body:?}");
            assert_eq!(snap.error, None, "{body:?}");
        }
        for body in ["", "  ", r#"{"jobs":null}"#, "{}"] {
            let home = home_with(Some(body));
            let snap = reader.refresh(&runner, home.path(), 2);
            assert!(snap.error.is_some(), "{body:?}");
        }
        assert!(runner.calls().is_empty());
        // Empty sqlite output means no executions.
        let home = home_with(Some(JOBS));
        fs::write(home.path().join("cron/executions.db"), b"").unwrap();
        let runner = FakeCommandRunner::new([ok("")]);
        let snap = reader.refresh(&runner, home.path(), 3);
        assert_eq!(snap.error, None);
        assert_eq!(snap.items.len(), 4);
    }

    #[test]
    fn malformed_jobs_retains_previous_rows() {
        let home = home_with(Some(JOBS));
        let runner = FakeCommandRunner::new([]);
        let mut reader = CronReader::new();
        reader.refresh(&runner, home.path(), 1);
        fs::write(home.path().join("cron/jobs.json"), "{not json").unwrap();
        let snap = reader.refresh(&runner, home.path(), 2);
        assert_eq!(snap.items.len(), 4, "stale rows retained");
        assert_eq!(
            snap.error.as_deref(),
            Some("cron jobs.json is not a job list")
        );
        assert_eq!(snap.fetched_ms, 2);
        fs::write(home.path().join("cron/jobs.json"), r#"{"jobs": 3}"#).unwrap();
        assert!(reader.refresh(&runner, home.path(), 3).error.is_some());
    }

    #[test]
    fn sqlite_failure_keeps_jobs_and_reports_error() {
        let home = home_with(Some(JOBS));
        fs::write(home.path().join("cron/executions.db"), b"").unwrap();
        let failed = Ok(CommandOutput {
            status: 1,
            stdout: vec![],
            stderr: b"Error: no such table: executions".to_vec(),
        });
        let runner = FakeCommandRunner::new([failed, Err(SourceError::Timeout), ok("not json")]);
        let mut reader = CronReader::new();
        for expected in [
            "cron executions unavailable: command exited with status 1",
            "cron executions unavailable: source timed out",
            "cron executions unavailable: invalid JSON array",
        ] {
            let snap = reader.refresh(&runner, home.path(), 1);
            assert_eq!(snap.error.as_deref(), Some(expected));
            assert_eq!(snap.items.len(), 4);
            assert_eq!(by_key(&snap.items, "cron:b2").state, ItemState::Failed);
        }
    }

    #[test]
    fn bare_array_and_lenient_fields() {
        let body = r#"[
            {"id": 42, "schedule": {"display": "hourly"}, "state": "paused"},
            {"id": "x", "schedule": "*/5 * * * *", "last_run_at": 1764300000123}
        ]"#;
        let (jobs, skipped) = parse_jobs(body.as_bytes()).unwrap();
        assert_eq!(skipped, 0);
        assert_eq!(jobs[0].id, "42");
        assert_eq!(jobs[0].name, "42");
        assert_eq!(jobs[0].schedule_display, "hourly");
        assert!(!jobs[0].enabled, "paused state implies disabled");
        assert_eq!(jobs[0].item_state(), ItemState::Cancelled);
        assert_eq!(jobs[1].schedule_display, "*/5 * * * *");
        assert!(jobs[1].enabled);
        assert_eq!(jobs[1].last_run_ms, 1_764_300_000_123);
        assert_eq!(jobs[1].item_state(), ItemState::Waiting);
        assert!(matches!(parse_jobs(b"42"), Err(CronError::Decode)));
    }

    #[test]
    fn option_like_paths_are_prefixed() {
        assert_eq!(option_safe(Path::new("-x/db")), Path::new("./-x/db"));
        assert_eq!(option_safe(Path::new("/h/db")), Path::new("/h/db"));
    }

    // End-to-end through the real sqlite3 CLI on a temp database; skipped if sqlite3 is absent.
    #[test]
    fn real_sqlite_readonly_query() {
        let home = home_with(Some(JOBS));
        let db = home.path().join("cron/executions.db");
        let created = Command::new("sqlite3")
            .arg(&db)
            .arg(
                "CREATE TABLE executions (job_id TEXT, status TEXT, error TEXT, finished_at TEXT);\
                 INSERT INTO executions VALUES ('a1','error','disk full','2026-11-28T03:00:00Z');\
                 INSERT INTO executions VALUES ('d4','ok',NULL,'2026-11-28T02:00:00Z');",
            )
            .status();
        match created {
            Ok(s) if s.success() => {}
            _ => return,
        }
        let mut reader = CronReader::new();
        let snap = reader.refresh(&RealCommandRunner, home.path(), 1);
        assert_eq!(snap.error, None);
        let a = by_key(&snap.items, "cron:a1");
        assert_eq!(a.state, ItemState::Failed);
        assert_eq!(a.attention.as_deref(), Some("disk full"));
        // Job state "running" still wins over an older ok execution.
        assert_eq!(by_key(&snap.items, "cron:d4").state, ItemState::Running);
    }

    // Host schema (id, job_id, status, started_at, finished_at, error): a chatty job must not
    // crowd out a daily job's newest failure.
    #[test]
    fn real_sqlite_newest_execution_per_job() {
        let home = home_with(Some(JOBS));
        let db = home.path().join("cron/executions.db");
        let mut sql = String::from(
            "CREATE TABLE executions (id INTEGER PRIMARY KEY, job_id TEXT, status TEXT, \
             started_at TEXT, finished_at TEXT, error TEXT);\
             INSERT INTO executions (job_id,status,started_at,finished_at,error) VALUES \
             ('a1','error','2026-11-20T02:00:00Z','2026-11-20T02:01:00Z','old daily failure');",
        );
        for i in 0..80 {
            sql.push_str(&format!(
                "INSERT INTO executions (job_id,status,started_at,finished_at,error) VALUES \
                 ('b2','ok','2026-11-27T{:02}:{:02}:00Z','2026-11-27T{:02}:{:02}:30Z',NULL);",
                i / 60,
                i % 60,
                i / 60,
                i % 60
            ));
        }
        sql.push_str(
            "INSERT INTO executions (job_id,status,started_at,finished_at,error) VALUES \
             ('b2','running','2026-11-28T00:00:00Z',NULL,NULL);",
        );
        match Command::new("sqlite3").arg(&db).arg(&sql).status() {
            Ok(s) if s.success() => {}
            _ => return,
        }
        let snap = CronReader::new().refresh(&RealCommandRunner, home.path(), 1);
        assert_eq!(snap.error, None);
        let a = by_key(&snap.items, "cron:a1");
        assert_eq!(a.state, ItemState::Failed);
        assert_eq!(a.attention.as_deref(), Some("old daily failure"));
        let b = by_key(&snap.items, "cron:b2");
        assert_eq!(b.state, ItemState::Waiting, "newest finished b2 run was ok");
        assert_eq!(b.attention, None);
    }

    #[test]
    fn next_run_profile_and_overdue() {
        let jobs = r#"{"jobs": [
            {"id": "n1", "name": "Digest", "schedule_display": "0 2 * * *", "enabled": true,
             "profile": "vesper", "next_run_at": "2026-11-29T02:00:00Z", "last_status": "ok",
             "last_run_at": "2026-11-28T02:00:00Z"},
            {"id": "n2", "name": "Paused", "schedule_display": "weekly", "enabled": false,
             "next_run_at": "2026-11-29T02:00:00Z"}
        ]}"#;
        let home = home_with(Some(jobs));
        let next = hsk_hermes::time::iso_to_millis("2026-11-29T02:00:00Z").unwrap() as u64;
        let mut reader = CronReader::new();
        let runner = FakeCommandRunner::new([]);
        let on_time = reader.refresh(&runner, home.path(), next - 60_000);
        let n1 = by_key(&on_time.items, "cron:n1");
        assert_eq!(
            n1.detail,
            "cron 0 2 * * * · profile vesper · next 2026-11-29 02:00Z · last ok"
        );
        assert_eq!(reader.jobs()[0].profile.as_deref(), Some("vesper"));
        // A disabled job's stale next_run_at is not shown as a schedule.
        assert!(!by_key(&on_time.items, "cron:n2").detail.contains("next"));
        let late = reader.refresh(&runner, home.path(), next + OVERDUE_GRACE_MS + 1);
        assert!(
            by_key(&late.items, "cron:n1")
                .detail
                .contains("next 2026-11-29 02:00Z (overdue)"),
            "{}",
            by_key(&late.items, "cron:n1").detail
        );
        let within = reader.refresh(&runner, home.path(), next + OVERDUE_GRACE_MS);
        assert!(!by_key(&within.items, "cron:n1").detail.contains("overdue"));
    }

    #[test]
    fn errors_drop_bodies_and_mask_credentials() {
        assert_eq!(
            safe_error(
                "HTTP 401: {\"error\":{\"message\":\"bad key sk-abc\"},\"prompt\":\"secret\"}"
            ),
            "HTTP 401"
        );
        assert_eq!(
            safe_error("Authorization: Bearer abcdef1234567890 failed"),
            "Authorization: [redacted] [redacted] failed"
        );
        assert_eq!(
            safe_error("using sk-proj-AAAA1111 now"),
            "using [redacted] now"
        );
        assert_eq!(
            safe_error("GET https://x.test/v1?api_key=zzz failed"),
            "GET [redacted] failed"
        );
        assert_eq!(
            safe_error("GET https://user:password@example.test/private failed"),
            "GET [redacted] failed"
        );
        assert_eq!(
            safe_error("token 0123456789abcdef0123456789abcdef rejected"),
            "token [redacted] rejected"
        );
        assert_eq!(
            safe_error("opaque a1b2c3d4e5f6a7b8c9d0e1f2a3b4 seen"),
            "opaque [redacted] seen"
        );
        assert_eq!(
            safe_error("<html>502 Bad Gateway</html>"),
            "error details withheld"
        );
        assert_eq!(
            safe_error("model route\nexhausted at /home/x/.hermes/cron"),
            "model route exhausted at /home/x/.hermes/cron"
        );
        let job = CronJob {
            id: "x".into(),
            name: "x".into(),
            schedule_display: "s".into(),
            enabled: true,
            last_status: Some("error".into()),
            state: None,
            last_error: Some("upstream 500 {\"messages\":[\"private prompt\"]}".into()),
            last_run_ms: 0,
            next_run_ms: 0,
            profile: None,
            last_execution: None,
        };
        let item = job.to_item();
        assert_eq!(item.attention.as_deref(), Some("upstream 500"));
        assert!(!item.detail.contains("private"), "{}", item.detail);
    }
}
