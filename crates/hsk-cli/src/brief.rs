//! Bounded, metadata-only reporting over supervisor ledgers and matching terminal receipts.
mod context;

use anyhow::{Context, Result, ensure};
use clap::Args;
use hsk_hermes::time::iso_to_millis;
use hsk_sources::{Environment, SourcesConfig, Visibility};
use hsk_tui::{Config, RuntimeConfig};
use nix::{
    fcntl::{OFlag, openat},
    sys::stat::Mode,
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

const DAY: i64 = 86_400_000;
const MAX_RUNS: usize = 1024;
const MAX_LEDGER: u64 = 4 * 1024 * 1024;
const MAX_META: u64 = 1024 * 1024;
const MAX_READ: u64 = 96 * 1024 * 1024;
const MAX_ROWS: usize = 100;

#[derive(Args)]
pub(crate) struct Brief {
    /// Read existing HK configuration. Uses normal per-user paths when unset.
    #[arg(long)]
    config: Option<PathBuf>,
    /// Write the report to this file. By default it is printed to stdout.
    #[arg(long)]
    output: Option<PathBuf>,
}

impl Brief {
    pub(crate) fn run(self) -> Result<u8> {
        let runtime = RuntimeConfig::from_environment(&Environment::capture());
        let file = self
            .config
            .as_ref()
            .cloned()
            .unwrap_or_else(|| runtime.config_path());
        let (mut cfg, profiles, enabled) = if file.try_exists()? {
            let c = Config::load(&file, runtime)?;
            (c.sources, c.exclude_profiles, c.enabled_sources)
        } else {
            ensure!(
                self.config.is_none(),
                "specified HK configuration does not exist"
            );
            (
                SourcesConfig::for_home(&runtime.home),
                Vec::new(),
                Config::default().enabled_sources,
            )
        };
        cfg.hermes_exclude_profiles.extend(profiles);
        if let Some(warning) = hsk_sources::visibility::personal_prefix_warning(&cfg) {
            eprintln!("hsk: warning: {warning}");
        }
        let policy = Visibility::new(&cfg);
        let now = hsk_types::now_rfc3339();
        let mut report = Report::default();
        if enabled.iter().any(|s| s == "runs") {
            report.collect(&cfg, &policy, iso_to_millis(&now)?)?;
        } else {
            report.disabled = true;
        }
        let mut md = report.markdown(&now);
        context::append(&mut md, &cfg, &policy, &enabled, iso_to_millis(&now)?);
        if enabled.iter().any(|s| s == "codex") {
            md.push_str(&crate::quota::brief_section(&cfg, iso_to_millis(&now)?));
        }
        if let Some(path) = self.output {
            let parent = path
                .parent()
                .filter(|v| !v.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            if let (Ok(directory), Ok(runs_root)) =
                (fs::canonicalize(parent), fs::canonicalize(&cfg.runs_root))
            {
                ensure!(
                    !directory.starts_with(runs_root),
                    "report output would overwrite the configured runs store"
                );
            }
            if let (Ok(output), Ok(config_path)) =
                (fs::canonicalize(&path), fs::canonicalize(&file))
            {
                ensure!(
                    output != config_path,
                    "report output would overwrite its configuration"
                );
            }
            if let Ok(m) = fs::symlink_metadata(&path) {
                ensure!(m.is_file(), "output must be a regular file");
            }
            let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
            tmp.as_file()
                .set_permissions(fs::Permissions::from_mode(0o600))?;
            tmp.write_all(md.as_bytes())?;
            tmp.persist(path)?;
        } else {
            io::stdout().lock().write_all(md.as_bytes())?;
        }
        Ok(0)
    }
}

/// Open a component relative to a pinned parent without following symlinks or blocking on FIFOs.
pub(super) fn child(parent: &File, name: &str, directory: bool) -> io::Result<File> {
    let mut flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    if directory {
        flags |= OFlag::O_DIRECTORY;
    }
    Ok(File::from(openat(parent, name, flags, Mode::empty())?))
}
/// Read a regular metadata file within per-file and aggregate bounds.
pub(super) fn read_file(
    parent: &File,
    name: &str,
    limit: u64,
    budget: &mut u64,
) -> io::Result<Vec<u8>> {
    let file = child(parent, name, false)?;
    let m = file.metadata()?;
    let cap = limit.min(*budget);
    if !m.is_file() || m.len() > cap {
        return Err(io::Error::other("metadata file exceeds bounds"));
    }
    let mut bytes = Vec::new();
    file.take(cap + 1).read_to_end(&mut bytes)?;
    *budget = budget.saturating_sub(bytes.len() as u64);
    if bytes.len() as u64 > cap {
        return Err(io::Error::other("metadata changed beyond bounds"));
    }
    Ok(bytes)
}
/// Check that an identifier is a single printable path component.
pub(super) fn safe_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 160
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
}
fn optional<T: for<'a> Deserialize<'a>>(
    parent: &File,
    name: &str,
    budget: &mut u64,
) -> io::Result<Option<T>> {
    match read_file(parent, name, MAX_META, budget) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(io::Error::other),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[derive(Default, Deserialize, serde::Serialize)]
#[serde(default)]
struct Scope {
    id: Option<String>,
    profile_name: Option<String>,
    scan_profile: Option<String>,
    tenant: Option<String>,
    project_id: Option<String>,
    cwd: Option<String>,
    workspace_path: Option<String>,
    session_id: Option<String>,
    workdir: Option<String>,
    profile: Option<String>,
    owner: Option<String>,
    board: Option<String>,
    project: Option<String>,
    workspace: Option<String>,
    session: Option<String>,
    path: Option<String>,
}
#[derive(Default, Deserialize)]
#[serde(default)]
struct Meta {
    #[serde(flatten)]
    origin: Scope,
    metadata: Scope,
    workdir: Option<String>,
    #[serde(default)]
    route: Route,
}
#[derive(Default, Deserialize)]
struct Route {
    model: Option<String>,
}
impl Meta {
    fn public(&self, policy: &Visibility) -> bool {
        self.workdir
            .as_deref()
            .is_none_or(|p| !policy.is_private(p))
            && [&self.origin, &self.metadata].into_iter().all(|scope| {
                // Only these structured metadata fields go into the shared record policy. Prompts,
                // task output and unknown JSON fields are discarded by the deserializer.
                serde_json::to_value(scope).is_ok_and(|record| policy.allows_record(&record))
                    && scope
                        .scan_profile
                        .as_deref()
                        .is_none_or(|p| policy.allows_profile(p))
                    && scope
                        .session
                        .as_deref()
                        .is_none_or(|p| !policy.is_private(p))
                    && scope
                        .path
                        .as_deref()
                        .is_none_or(|p| !policy.is_private_path(Path::new(p)))
            })
    }
}
fn valid_usd(cost: Option<f64>) -> Option<f64> {
    cost.filter(|v| v.is_finite() && *v >= 0.)
}

#[derive(Deserialize)]
struct Event {
    #[serde(rename = "type")]
    kind: String,
    ts: String,
    run_id: String,
    #[serde(default)]
    seq: u64,
    #[serde(default)]
    task_id: String,
    #[serde(default)]
    attempt: u32,
    #[serde(default)]
    status: String,
    accepted: Option<bool>,
    until_ms: Option<i64>,
    cost_usd: Option<f64>,
    #[serde(flatten)]
    scope: Meta,
}
#[derive(Deserialize)]
struct Receipt {
    run_id: String,
    task_id: String,
    attempt: u32,
    status: String,
    #[serde(default)]
    served_models: Vec<String>,
    ended_at: Option<String>,
    cost_usd: Option<f64>,
    actual_cost_usd: Option<f64>,
    #[serde(default)]
    usage: Money,
    #[serde(flatten)]
    scope: Meta,
}
#[derive(Default, Deserialize)]
struct Money {
    cost_usd: Option<f64>,
}
#[derive(Deserialize)]
struct ResultVerdict {
    task_id: String,
    ended_at: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    served_models: Vec<String>,
    acceptance_note: Option<String>,
}
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Outcome {
    Completed,
    Failed,
    Blocked,
    Cancelled,
}
impl Outcome {
    fn name(&self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Blocked => "blocked",
            Self::Cancelled => "cancelled",
        }
    }
}
// The absolute URL path identifies the regular ledger opened for this row. Encode every
// byte outside the unreserved set so a path cannot create a second Markdown link or line.
fn ledger_link(path: &Path) -> String {
    use std::fmt::Write as _;
    let mut result = String::new();
    for &b in path.as_os_str().as_encoded_bytes() {
        if b.is_ascii_alphanumeric() || b"/._~-".contains(&b) {
            result.push(char::from(b));
        } else {
            let _ = write!(result, "%{b:02X}");
        }
    }
    result
}
struct Row {
    ledger: String,
    line: usize,
    time: i64,
    ts: String,
    run: String,
    task: String,
    attempt: u32,
    outcome: Outcome,
    acceptance: &'static str,
    model: String,
    cost: Option<f64>,
}
#[derive(Default)]
struct Report {
    rows: BTreeMap<(String, String), Row>,
    incomplete: bool,
    disabled: bool,
}

fn model_evidence(requested: Option<&str>, observed: &[String]) -> String {
    let valid = |s: &str| {
        !s.is_empty()
            && s.len() <= 128
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/._:-".contains(&b))
    };
    let Some(r) = requested.filter(|s| valid(s)) else {
        return "unknown".into();
    };
    let names: Vec<_> = observed.iter().filter(|s| valid(s)).take(4).collect();
    if names.is_empty() {
        return "unknown".into();
    }
    let verdict = if names.iter().all(|s| s.as_str() == r) {
        "match"
    } else {
        "name mismatch"
    };
    let quoted = names
        .into_iter()
        .map(|s| format!("`{s}`"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{verdict}: `{r}` → {quoted}")
}
impl Report {
    fn collect(&mut self, cfg: &SourcesConfig, policy: &Visibility, now: i64) -> Result<()> {
        let path = &cfg.runs_root;
        let root = match OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
            .open(path)
        {
            Ok(f) => f,
            Err(_) => {
                self.incomplete = true;
                return Ok(());
            }
        };
        let absolute = std::path::absolute(path)?;
        if policy.is_private_path(&absolute) {
            return Ok(());
        }
        let mut dirs = Vec::new();
        for (index, next) in fs::read_dir(path).context("list HK runs")?.enumerate() {
            if index >= MAX_RUNS {
                self.incomplete = true;
                break;
            }
            let Ok(entry) = next else {
                self.incomplete = true;
                continue;
            };
            if entry.file_type().is_ok_and(|t| t.is_dir())
                && let Some(name) = entry.file_name().to_str()
                && safe_id(name)
                && !policy.is_private_path(&absolute.join(name))
            {
                dirs.push(name.to_owned());
            }
        }
        dirs.sort();
        let mut budget = MAX_READ;
        for name in dirs {
            if budget == 0 {
                self.incomplete = true;
                break;
            }
            let result = child(&root, &name, true).and_then(|dir| {
                self.run_dir(
                    &dir,
                    &absolute.join(&name).join("run.jsonl"),
                    now,
                    policy,
                    &mut budget,
                )
            });
            if result.is_err() {
                self.incomplete = true;
            }
        }
        Ok(())
    }
    fn run_dir(
        &mut self,
        dir: &File,
        path: &Path,
        now: i64,
        policy: &Visibility,
        budget: &mut u64,
    ) -> io::Result<()> {
        if optional::<Meta>(dir, "launch.json", budget)?.is_some_and(|m| !m.public(policy)) {
            return Ok(());
        }
        let bytes = match read_file(dir, "run.jsonl", MAX_LEDGER, budget) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            r => r?,
        };
        let mut last: BTreeMap<String, ((i64, u64, usize), Event)> = BTreeMap::new();
        let mut hidden_tasks = BTreeSet::new();
        let mut linkable = true;
        let mut run_id = None;
        let mut ended = None;
        let mut started = BTreeMap::new();
        for (ix, line) in bytes
            .split(|b| *b == b'\n')
            .enumerate()
            .filter(|(_, s)| !s.is_empty())
        {
            if ix >= 32_768 || line.len() > 64 * 1024 {
                return Err(io::Error::other("ledger exceeds bounds"));
            }
            let event: Event = serde_json::from_slice(line).map_err(io::Error::other)?;
            let time = iso_to_millis(&event.ts).map_err(io::Error::other)?;
            if !safe_id(&event.run_id) || policy.is_private(&event.run_id) {
                return Ok(());
            }
            if run_id.get_or_insert_with(|| event.run_id.clone()) != &event.run_id {
                return Err(io::Error::other("inconsistent run identity"));
            }
            if !event.scope.public(policy) {
                if event.task_id.is_empty() {
                    return Ok(());
                }
                linkable = false;
                hidden_tasks.insert(event.task_id.clone());
                continue;
            }
            if time > now {
                linkable = false;
                continue;
            }
            if event.kind == "run_finished" {
                ended = Some(time);
                continue;
            }
            if !matches!(
                event.kind.as_str(),
                "task_queued" | "task_started" | "task_finished" | "task_blocked"
            ) {
                continue;
            }
            if !safe_id(&event.task_id) || policy.is_private(&event.task_id) {
                linkable = false;
                continue;
            }
            if event.kind == "task_started" {
                started.insert((event.task_id.clone(), event.attempt), time);
            }
            let order = (time, event.seq, ix);
            let key = event.task_id.clone();
            if last.get(&key).is_none_or(|(prior, previous)| {
                if prior.1 != 0 && event.seq != 0 {
                    (prior.1, prior.0, prior.2) < (event.seq, time, ix)
                } else if prior.0 == time
                    && previous.attempt > 0
                    && event.attempt > 0
                    && previous.attempt != event.attempt
                {
                    previous.attempt < event.attempt
                } else {
                    *prior < order
                }
            }) {
                last.insert(key, (order, event));
            }
        }
        let tasks = match child(dir, "tasks", true) {
            Ok(v) => Some(v),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let mut pending = Vec::new();
        for (id, ((time, _, ix), e)) in last {
            if time < now - DAY || hidden_tasks.contains(&id) {
                linkable = false;
                continue;
            }
            let outcome = match (e.kind.as_str(), e.status.as_str()) {
                ("task_finished", "done") => Outcome::Completed,
                ("task_finished", "failed" | "timed_out" | "budget_exceeded" | "max_turns") => {
                    Outcome::Failed
                }
                ("task_finished", "cancelled") => Outcome::Cancelled,
                ("task_blocked", _) if ended.is_none() && e.until_ms.is_none_or(|t| t > now) => {
                    Outcome::Blocked
                }
                _ => {
                    linkable = false;
                    continue;
                }
            };
            let task = match tasks.as_ref().map(|p| child(p, &id, true)).transpose() {
                Ok(v) => v,
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(_) => {
                    self.incomplete = true;
                    linkable = false;
                    continue;
                }
            };
            let mut cost = valid_usd(e.cost_usd);
            let mut requested = None;
            let mut observed = Vec::new();
            let mut acceptance = match e.accepted {
                Some(true) => "accepted",
                Some(false) => "rejected",
                None => "unknown",
            };
            if let Some(task) = task {
                let extra = (|| -> io::Result<bool> {
                    if let Some(meta) = optional::<Meta>(&task, "spec.json", budget)? {
                        if !meta.public(policy) {
                            return Ok(false);
                        }
                        requested = meta.route.model;
                    }
                    let receipt = optional::<Receipt>(&task, "receipt.json", budget)?;
                    if receipt.as_ref().is_some_and(|r| !r.scope.public(policy)) {
                        return Ok(false);
                    }
                    let matched = receipt.as_ref().filter(|r| {
                        r.run_id == e.run_id
                            && r.task_id == id
                            && r.attempt == e.attempt
                            && r.status == e.status
                    });
                    if let Some(r) = matched {
                        if !r.scope.public(policy) {
                            return Ok(false);
                        }
                        cost = valid_usd(r.actual_cost_usd)
                            .or(cost)
                            .or_else(|| valid_usd(r.cost_usd))
                            .or_else(|| valid_usd(r.usage.cost_usd));
                        observed.clone_from(&r.served_models);
                    }
                    if e.kind == "task_finished"
                        && let Some(record) =
                            optional::<ResultVerdict>(&task, "result.json", budget)?
                        && record.task_id == id
                        && (record.status == e.status
                            || record.status.is_empty() && matched.is_some())
                    {
                        // A legacy run may lack receipts. Only bind the sole first attempt's result
                        // when the recorded run start/end bracket the matching task and result.
                        let sole_first = receipt.is_none()
                            && e.attempt == 1
                            && ended.is_some_and(|end| {
                                iso_to_millis(&record.ended_at).ok().is_some_and(|t| {
                                    started
                                        .get(&(id.clone(), 1))
                                        .is_some_and(|start| *start <= t && t <= end)
                                })
                            });
                        if matched.is_some_and(|r| r.ended_at.as_ref() == Some(&record.ended_at))
                            || sole_first
                        {
                            if observed.is_empty() {
                                observed = record.served_models;
                            }
                            if e.accepted.is_none()
                                && record.acceptance_note.is_some_and(|n| !n.is_empty())
                            {
                                acceptance = "inconclusive";
                            }
                        }
                    }
                    Ok(true)
                })();
                match extra {
                    Ok(true) => {}
                    Ok(false) => {
                        linkable = false;
                        continue;
                    }
                    Err(_) => {
                        self.incomplete = true;
                        linkable = false;
                        continue;
                    }
                }
            }
            let row = Row {
                model: model_evidence(requested.as_deref(), &observed),
                ledger: ledger_link(path),
                line: ix + 1,
                time,
                ts: e.ts,
                run: e.run_id.clone(),
                task: id.clone(),
                attempt: e.attempt,
                outcome,
                acceptance,
                cost,
            };
            pending.push(((e.run_id, id), row));
        }
        // A direct link opens the whole ledger. A public per-task summary may still be shown
        // when sibling evidence is private/unverified, but do not link to that raw document.
        for (key, mut row) in pending {
            if !linkable {
                row.ledger.clear();
            }
            if self
                .rows
                .get(&key)
                .is_none_or(|previous| previous.time < row.time)
            {
                self.rows.insert(key, row);
            }
        }
        Ok(())
    }
    fn markdown(&self, now: &str) -> String {
        use std::fmt::Write as _;
        let mut md = format!(
            "# HK brief\n\nLast 24 hours ending {now}. Completed, failed and blocked counts cover latest public HK task states evidenced inside this window. Cost covers final attempts with explicitly recorded USD values.\n\n"
        );
        let mut sorted: Vec<_> = self.rows.values().collect();
        sorted.sort_by_key(|r| (std::cmp::Reverse(r.time), &r.run, &r.task));
        for group in [
            Outcome::Completed,
            Outcome::Failed,
            Outcome::Blocked,
            Outcome::Cancelled,
        ] {
            let _ = writeln!(
                md,
                "- {}: {}",
                group.name(),
                sorted.iter().filter(|r| r.outcome == group).count()
            );
        }
        let known: Vec<_> = sorted.iter().filter_map(|r| r.cost).collect();
        let unknown = sorted.len() - known.len();
        if known.is_empty() {
            md.push_str("\nRecorded final-attempt cost: unknown.\n");
        } else {
            let sum: f64 = known.iter().sum();
            let _ = writeln!(
                md,
                "\nRecorded final-attempt cost: USD {sum:.6} across {} tasks. Unknown for {unknown} tasks.",
                known.len()
            );
        }
        md.push_str(if self.disabled {
            "\nCoverage: runs source disabled.\n"
        } else if self.incomplete {
            "\nCoverage: incomplete. Missing, invalid or oversized evidence was omitted.\n"
        } else {
            "\nCoverage: available task ledgers.\n"
        });
        if sorted.is_empty() {
            md.push_str("\nNo qualifying task evidence.\n");
            return md;
        }
        md.push_str("\n| Run | Task | Evidence time | Outcome | Attempt | Acceptance | Requested / observed model | Evidence |\n|---|---|---|---|---:|---|---|---|\n");
        for r in sorted.iter().take(MAX_ROWS) {
            let evidence = if r.ledger.is_empty() {
                format!("ledger line {}", r.line)
            } else {
                format!("[ledger line {}]({})", r.line, r.ledger)
            };
            let _ = writeln!(
                md,
                "| `{}` | `{}` | {} | {} | {} | {} | {} | {} |",
                r.run,
                r.task,
                r.ts,
                r.outcome.name(),
                r.attempt,
                r.acceptance,
                r.model,
                evidence
            );
        }
        if sorted.len() > MAX_ROWS {
            let _ = writeln!(
                md,
                "\n{} additional task rows omitted from display.",
                sorted.len() - MAX_ROWS
            );
        }
        md
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn rolling_window_uses_both_inclusive_edges_and_filters_future_rows() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join("run");
        fs::create_dir(&folder).unwrap();
        let end = "2026-04-02T12:00:00.000Z";
        let mut events = String::new();
        for (id, ts) in [
            ("before", "2026-04-01T11:59:59.999Z"),
            ("start", "2026-04-01T12:00:00.000Z"),
            ("end", end),
            ("after", "2026-04-02T12:00:00.001Z"),
        ] {
            events.push_str(&json!({"type":"task_finished","ts":ts,"run_id":"r","task_id":id,"attempt":1,"status":"done"}).to_string());
            events.push('\n');
        }
        fs::write(folder.join("run.jsonl"), events).unwrap();
        let mut cfg = SourcesConfig::for_home(home.path());
        cfg.runs_root = home.path().to_owned();
        let mut report = Report::default();
        report
            .collect(&cfg, &Visibility::new(&cfg), iso_to_millis(end).unwrap())
            .unwrap();
        assert_eq!(
            report
                .rows
                .keys()
                .map(|(_, t)| t.as_str())
                .collect::<Vec<_>>(),
            ["end", "start"]
        );
    }
}
