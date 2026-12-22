//! Incremental run ledgers and event tails with process-start identity checks.
use crate::{
    FleetItem, ItemState, SourceError, SourceKind, SourceSnapshot, SourcesConfig,
    backend::OUTPUT_LIMIT,
    util,
    visibility::{Visibility, nonempty},
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

/// Liveness backend compares the PID's start time, preventing PID-reuse mistakes.
pub trait ProcessLiveness: Send + Sync {
    /// True only if this exact process is still alive.
    fn is_alive(&self, pid: u32, start_time: u64) -> bool;
}
/// Linux /proc liveness implementation; zombie processes are not alive.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcLiveness;
impl ProcessLiveness for ProcLiveness {
    fn is_alive(&self, pid: u32, start_time: u64) -> bool {
        fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| parse_proc_stat(&s))
            .is_some_and(|(state, start)| state != 'Z' && state != 'X' && start == start_time)
    }
}
/// Decode Linux stat's state and start ticks despite spaces or parentheses in comm.
pub fn parse_proc_stat(stat: &str) -> Option<(char, u64)> {
    let (_, rest) = stat.rsplit_once(')')?;
    let fields: Vec<_> = rest.split_whitespace().collect();
    Some((
        fields.first()?.chars().next()?,
        fields.get(19)?.parse().ok()?,
    ))
}
/// In-memory process identities for hermetic tests.
#[derive(Debug, Default, Clone)]
pub struct FakeLiveness {
    /// PID/start-time pairs considered alive.
    pub alive: BTreeSet<(u32, u64)>,
}
impl ProcessLiveness for FakeLiveness {
    fn is_alive(&self, pid: u32, start_time: u64) -> bool {
        self.alive.contains(&(pid, start_time))
    }
}

#[derive(Debug, Default, Clone)]
pub(crate) struct Cursor {
    identity: Option<(u64, u64)>,
    modified: Option<std::time::SystemTime>,
    offset: u64,
    pending: Vec<u8>,
    dropping: bool,
    lines: u64,
}
pub(crate) struct Batch {
    pub(crate) records: Vec<Value>,
    pub(crate) skipped: u32,
    pub(crate) reset: bool,
}
impl Cursor {
    fn read(&mut self, path: &Path) -> Result<Batch, SourceError> {
        self.read_limit(path, OUTPUT_LIMIT, usize::MAX, false)
    }
    pub(crate) fn read_limit(
        &mut self,
        path: &Path,
        line_limit: usize,
        limit: usize,
        compact: bool,
    ) -> Result<Batch, SourceError> {
        self.scan(path, line_limit, limit, compact, false)
    }
    pub(crate) fn read_codex(&mut self, path: &Path) -> Result<Batch, SourceError> {
        self.scan(path, 1024 * 1024, 2, false, true)
    }
    fn scan(
        &mut self,
        path: &Path,
        line_limit: usize,
        limit: usize,
        compact: bool,
        codex: bool,
    ) -> Result<Batch, SourceError> {
        if !fs::metadata(path)?.is_file() {
            return Err(SourceError::Decode("regular JSONL file"));
        }
        let mut file = File::open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(SourceError::Decode("JSONL file"));
        }
        let identity = (meta.dev(), meta.ino());
        let reset = self.identity != Some(identity)
            || meta.len() < self.offset
            || (meta.len() == self.offset && self.modified != meta.modified().ok());
        let mut next = if reset {
            Self {
                identity: Some(identity),
                ..Default::default()
            }
        } else {
            self.clone()
        };
        next.modified = meta.modified().ok();
        file.seek(SeekFrom::Start(next.offset))?;
        let mut batch = Batch {
            records: vec![],
            skipped: 0,
            reset,
        };
        let mut buffer = [0u8; 8192];
        // Snapshot the length: a producer cannot make a refresh run forever by appending.
        let mut file = file.take(meta.len().saturating_sub(next.offset));
        loop {
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            next.offset += n as u64;
            for &byte in &buffer[..n] {
                if byte == b'\n' {
                    if next.dropping {
                        batch.skipped += 1;
                    } else if !next.pending.is_empty() {
                        let parsed = if codex {
                            crate::codex::decode_record(&next.pending)
                        } else {
                            serde_json::from_slice::<Value>(&next.pending).map(Some)
                        };
                        match parsed {
                            Ok(Some(v))
                                if v.is_object()
                                    && v.get("type").and_then(Value::as_str).is_some() =>
                            {
                                if codex {
                                    if next.lines == 0 && v["type"] != "session_meta" {
                                        return Err(SourceError::Decode(
                                            "first-line session metadata",
                                        ));
                                    }
                                    if next.lines == 0 {
                                        batch.records.push(v);
                                    } else if v["type"] == "event_msg"
                                        && v["payload"]["type"] == "token_count"
                                        && v["payload"]["rate_limits"]["primary"]["used_percent"]
                                            .as_f64()
                                            .is_some_and(|n| {
                                                n.is_finite() && (0.0..=100.0).contains(&n)
                                            })
                                    {
                                        batch.records.retain(|v| v["type"] == "session_meta");
                                        // Already reduced to quota metadata by `decode_record`.
                                        batch.records.push(v);
                                    }
                                } else {
                                    let v = if compact { compact_event(v) } else { v };
                                    batch.records.push(v);
                                    if batch.records.len() > limit {
                                        batch.records.remove(0);
                                    }
                                }
                            }
                            Ok(None) => {}
                            _ => batch.skipped += 1,
                        }
                    }
                    if codex
                        && next.lines == 0
                        && batch
                            .records
                            .first()
                            .is_none_or(|v| v["type"] != "session_meta")
                    {
                        return Err(SourceError::Decode("first-line session metadata"));
                    }
                    next.lines += 1;
                    next.pending.clear();
                    next.dropping = false;
                } else if !next.dropping {
                    if next.pending.len() == line_limit {
                        next.pending.clear();
                        next.dropping = true;
                    } else {
                        next.pending.push(byte);
                    }
                }
            }
        }
        if codex
            && next.lines == 0
            && let Ok(Some(value)) = crate::codex::decode_record(&next.pending)
            && value["type"] == "session_meta"
        {
            batch.records.push(value);
        }
        *self = next;
        Ok(batch)
    }
}

/// Evidence files associated with a task; readers never modify them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskEvidence {
    /// Structured task result.
    pub result: PathBuf,
    /// Structured receipt.
    pub receipt: PathBuf,
    /// Append-only events.
    pub events: PathBuf,
    /// External worker log.
    pub worker_log: PathBuf,
}
/// Construct task evidence paths, rejecting traversal and non-component task IDs.
pub fn evidence_paths(run_dir: &Path, task_id: &str) -> Option<TaskEvidence> {
    if !valid_id(task_id) {
        return None;
    }
    let task = run_dir.join("tasks").join(task_id);
    Some(TaskEvidence {
        result: task.join("result.json"),
        receipt: task.join("receipt.json"),
        events: task.join("events.jsonl"),
        worker_log: task.join("worker.log"),
    })
}
fn valid_id(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && !s.contains(['/', '\\'])
}

#[derive(Debug, Default)]
struct RunCache {
    cursor: Cursor,
    run: Option<FleetItem>,
    tasks: BTreeMap<String, FleetItem>,
    cooldowns: BTreeMap<String, u64>,
    finished: bool,
}
/// Name of a run directory, which is also its location beneath the runs root.
fn dir_name(dir: &Path) -> String {
    dir.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}
/// A run row whose origin records its directory beneath the runs root.
fn run_row(dir: &Path) -> FleetItem {
    let name = dir_name(dir);
    let mut run = util::row(
        format!("runs:{}", dir.display()),
        SourceKind::HskRun,
        name.clone(),
    );
    run.origin.path = nonempty(&name);
    run
}

impl RunCache {
    fn apply(&mut self, records: Vec<Value>, dir: &Path, now: u64, visibility: &Visibility) -> u32 {
        let run_key = format!("runs:{}", dir.display());
        let name = dir_name(dir);
        let run = self.run.get_or_insert_with(|| run_row(dir));
        let mut skipped = 0;
        for v in records {
            let ts = util::timestamp(&v["ts"]);
            run.updated_ms = run.updated_ms.max(ts);
            match v["type"].as_str().unwrap_or_default() {
                "run_started" => {
                    let id = util::string(&v, "run_id");
                    if !id.is_empty() {
                        run.title = util::line(&id);
                        run.origin.session = nonempty(&id);
                    }
                    run.state = ItemState::Running;
                    self.finished = false;
                }
                "run_finished" => {
                    self.finished = true;
                    run.state = if v["failed"].as_u64().unwrap_or(0) > 0 {
                        ItemState::Failed
                    } else {
                        ItemState::Done
                    };
                }
                "task_queued" | "task_started" | "task_finished" | "task_blocked" => {
                    let id = util::string(&v, "task_id");
                    if !valid_id(&id) {
                        skipped += 1;
                        continue;
                    }
                    let task = self.tasks.entry(id.clone()).or_insert_with(|| {
                        let mut item = util::row(
                            format!("{run_key}:task:{id}"),
                            SourceKind::HskTask,
                            id.clone(),
                        );
                        item.parent = Some(run_key.clone());
                        item.origin.path = Some(format!("{name}/{id}"));
                        if visibility.allows_item(run) && visibility.allows_item(&item) {
                            let spec = dir.join("tasks").join(&id).join("spec.json");
                            if fs::symlink_metadata(&spec).is_ok_and(|m| m.is_file())
                                && let Ok(file) = File::open(spec)
                            {
                                #[derive(serde::Deserialize)]
                                struct Location {
                                    workdir: Option<String>,
                                    #[serde(default)]
                                    metadata: Value,
                                }
                                if let Ok(loc) = serde_json::from_reader::<_, Location>(
                                    file.take(4 * 1024 * 1024),
                                ) {
                                    item.origin.workspace = loc.workdir;
                                    item.origin.apply_task_scope(&loc.metadata);
                                }
                            }
                        }
                        item
                    });
                    task.origin.session = run.origin.session.clone();
                    // Evidence files of a private run or task are never opened.
                    let private = !visibility.allows_item(run) || !visibility.allows_item(task);
                    if let Some(until) = v["until_ms"]
                        .as_u64()
                        .filter(|_| v["type"] == "task_blocked")
                    {
                        self.cooldowns.insert(id.clone(), until);
                    } else {
                        self.cooldowns.remove(&id);
                    }
                    task.updated_ms = ts;
                    task.state = match v["type"].as_str() {
                        Some("task_queued") => ItemState::Waiting,
                        Some("task_started") => ItemState::Running,
                        Some("task_blocked") => ItemState::Blocked,
                        _ => terminal_state(&v["status"]),
                    };
                    task.detail = v["attempt"]
                        .as_u64()
                        .map(|n| format!("attempt {n}"))
                        .unwrap_or_default();
                    task.attention = if task.state == ItemState::Blocked {
                        Some(
                            v["until_ms"]
                                .as_u64()
                                .map(|until| {
                                    format!(
                                        "cooling down {}s (rate limited)",
                                        until.saturating_sub(now).div_ceil(1000)
                                    )
                                })
                                .unwrap_or_else(|| "waiting on dependencies".into()),
                        )
                    } else {
                        None
                    };
                    if private {
                        // State only; the row is withheld from every snapshot.
                    } else if v["status"] == "done" && v["accepted"] == false {
                        task.state = ItemState::NeedsYou;
                        let reason = fs::File::open(
                            dir.join("tasks").join(&task.title).join("acceptance.json"),
                        )
                        .ok()
                        .and_then(|f| {
                            serde_json::from_reader::<_, hsk_types::AcceptanceReport>(
                                f.take(4 * 1024 * 1024),
                            )
                            .ok()
                        })
                        .and_then(|r| r.checks.into_iter().find(|c| !c.passed))
                        .and_then(|c| c.reasons.into_iter().next())
                        .unwrap_or_else(|| "acceptance check failed".into());
                        task.attention = Some(format!("not accepted: {}", util::line(&reason)));
                    } else if v["status"] == "done" && v["accepted"].is_null() {
                        let note =
                            fs::File::open(dir.join("tasks").join(&task.title).join("result.json"))
                                .ok()
                                .and_then(|f| {
                                    serde_json::from_reader::<_, serde_json::Value>(
                                        f.take(4 * 1024 * 1024),
                                    )
                                    .ok()
                                })
                                .and_then(|v| v["acceptance_note"].as_str().map(str::to_owned));
                        if let Some(note) = note {
                            task.state = ItemState::NeedsYou;
                            task.attention = Some(util::line(&note));
                        }
                    } else if v["status"] == "done" && v["accepted"] == true {
                        task.detail.push_str(" · accepted");
                    }
                }
                _ => skipped += 1,
            }
        }
        skipped
    }
}

fn terminal_state(value: &Value) -> ItemState {
    // Use the stable shared status contract, but never reject a future status.
    match serde_json::from_value::<hsk_types::Status>(value.clone()) {
        Ok(hsk_types::Status::Done) => ItemState::Done,
        Ok(hsk_types::Status::Cancelled) => ItemState::Cancelled,
        Ok(_) => ItemState::Failed,
        Err(_) => ItemState::Unknown,
    }
}

/// Incrementally reconciles all ledgers beneath a configured runs root.
#[derive(Debug)]
pub struct RunsReader {
    root: PathBuf,
    runs: BTreeMap<PathBuf, RunCache>,
    snapshot: SourceSnapshot,
    max_age_days: u64,
    visibility: Visibility,
}
impl RunsReader {
    /// Create an empty cache for a root; no I/O occurs until refresh.
    ///
    /// The default visibility policy applies until [`Self::visibility`] is called.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            max_age_days: u64::MAX,
            runs: BTreeMap::new(),
            snapshot: SourceSnapshot::default(),
            visibility: Visibility::default(),
        }
    }
    /// Set the history horizon; old inactive ledgers are skipped using metadata before opening.
    pub fn max_age_days(&mut self, days: u64) {
        self.max_age_days = days;
    }
    /// Apply `config`'s visibility policy: private run directories are never opened, and private
    /// runs and tasks are withheld from items, counts and evidence.
    pub fn visibility(&mut self, config: &SourcesConfig) {
        self.visibility = Visibility::new(config);
    }
    /// Last successfully observed items, including stale rows on read failure.
    pub fn items(&self) -> &[FleetItem] {
        &self.snapshot.items
    }
    /// Resolve evidence for a cached public task key.
    pub fn evidence(&self, key: &str) -> Option<TaskEvidence> {
        for (dir, cache) in &self.runs {
            if cache
                .run
                .as_ref()
                .is_some_and(|r| !self.visibility.allows_item(r))
            {
                continue;
            }
            for (id, item) in &cache.tasks {
                if item.key == key && self.visibility.allows_item(item) {
                    return evidence_paths(dir, id);
                }
            }
        }
        None
    }
    /// Read only appended bytes and reconcile unfinished runs with process liveness.
    pub fn refresh(&mut self, liveness: &dyn ProcessLiveness, now: u64) -> SourceSnapshot {
        let dirs = match util::entries(&self.root) {
            Ok(d) => d,
            Err(e) => {
                self.snapshot.failed(e, now);
                self.visibility.retain(&mut self.snapshot.items);
                return self.snapshot.clone();
            }
        };
        let mut snapshot = SourceSnapshot {
            fetched_ms: now,
            ..Default::default()
        };
        let present: BTreeSet<_> = dirs.iter().collect();
        self.runs.retain(|p, _| present.contains(p));
        for dir in dirs {
            let ledger = dir.join("run.jsonl");
            if dir
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with('.'))
            {
                continue;
            }
            // A private run directory is skipped before any file beneath it is touched.
            if !self.visibility.allows_item(&run_row(&dir)) {
                self.runs.remove(&dir);
                continue;
            }
            if !ledger.exists() && !self.runs.contains_key(&dir) {
                if dir.join("launch.json").is_file() {
                    let mut run = run_row(&dir);
                    run.state = ItemState::Failed;
                    run.attention = Some("did not start".into());
                    run.detail = log_tail(&dir.join("hsk.log"));
                    run.updated_ms = util::modified(&dir.join("launch.json"));
                    snapshot.items.push(run);
                }
                continue;
            }
            let modified = util::modified(&ledger);
            if now.saturating_sub(modified) > self.max_age_days.saturating_mul(86_400_000)
                && !fs::read_to_string(dir.join("supervisor.pid"))
                    .ok()
                    .and_then(|s| supervisor_identity(&s))
                    .is_some_and(|(pid, start)| liveness.is_alive(pid, start))
            {
                self.runs.remove(&dir);
                continue;
            }
            let cache = self.runs.entry(dir.clone()).or_default();
            let unchanged = cache.finished
                && fs::metadata(&ledger).is_ok_and(|m| {
                    cache.cursor.identity == Some((m.dev(), m.ino()))
                        && cache.cursor.offset == m.len()
                        && cache.cursor.modified == m.modified().ok()
                });
            let bad = match if unchanged {
                Ok(Batch {
                    records: vec![],
                    skipped: 0,
                    reset: false,
                })
            } else {
                cache.cursor.read(&ledger)
            } {
                Ok(batch) => {
                    if batch.reset {
                        cache.run = None;
                        cache.tasks.clear();
                        cache.cooldowns.clear();
                        cache.finished = false;
                    }
                    batch.skipped + cache.apply(batch.records, &dir, now, &self.visibility)
                }
                Err(_) => 1,
            };
            // Malformed records of a run found private (by its run id) are not counted.
            if cache
                .run
                .as_ref()
                .is_none_or(|r| self.visibility.allows_item(r))
            {
                snapshot.skipped += bad;
            }
            if !cache.finished {
                let alive = fs::read_to_string(dir.join("supervisor.pid"))
                    .ok()
                    .and_then(|s| supervisor_identity(&s))
                    .is_some_and(|(pid, start)| liveness.is_alive(pid, start));
                if let Some(run) = &mut cache.run {
                    run.state = if alive {
                        ItemState::Running
                    } else {
                        ItemState::Failed
                    };
                    run.attention = (!alive).then(|| "supervisor died".into());
                }
            } else if let Some(run) = &mut cache.run {
                run.attention = None;
            }
        }
        let visibility = &self.visibility;
        for cache in self.runs.values_mut() {
            for (id, until) in &cache.cooldowns {
                if let Some(task) = cache.tasks.get_mut(id) {
                    task.attention = Some(format!(
                        "cooling down {}s (rate limited)",
                        until.saturating_sub(now).div_ceil(1000)
                    ));
                }
            }
            // A private run withholds all of its tasks; a private task only itself.
            if cache
                .run
                .as_ref()
                .is_some_and(|r| !visibility.allows_item(r))
            {
                continue;
            }
            snapshot.items.extend(cache.run.iter().cloned());
            snapshot.items.extend(
                cache
                    .tasks
                    .values()
                    .filter(|t| visibility.allows_item(t))
                    .cloned(),
            );
        }
        self.snapshot = snapshot;
        self.snapshot.clone()
    }
}
/// Decode pid/start-time JSON or a two-field whitespace record.
pub fn supervisor_identity(text: &str) -> Option<(u32, u64)> {
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        return Some((
            v["pid"].as_u64()?.try_into().ok()?,
            v.get("start_time")
                .or_else(|| v.get("start_time_ticks"))?
                .as_u64()?,
        ));
    }
    let mut fields = text.split_whitespace();
    Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?))
}

/// Per-file incremental event tail preserving future event objects unchanged.
#[derive(Debug, Default)]
pub struct EventTail {
    files: BTreeMap<PathBuf, (Cursor, SourceSnapshot<Value>)>,
}
impl EventTail {
    /// Refresh a file and retain at most `limit` complete records, tolerating partial lines.
    pub fn refresh(&mut self, path: &Path, limit: usize, now: u64) -> SourceSnapshot<Value> {
        let (cursor, snapshot) = self.files.entry(path.into()).or_default();
        match cursor.read_limit(path, 1024 * 1024, limit, true) {
            Ok(batch) => {
                if batch.reset {
                    snapshot.items.clear();
                }
                snapshot.items.extend(batch.records);
                if snapshot.items.len() > limit {
                    snapshot.items.drain(..snapshot.items.len() - limit);
                }
                snapshot.skipped = batch.skipped;
                snapshot.error = None;
                snapshot.fetched_ms = now;
            }
            Err(e) => snapshot.failed(e, now),
        }
        snapshot.clone()
    }
    /// Number of bytes already consumed, including a pending partial record.
    pub fn offset(&self, path: &Path) -> u64 {
        self.files.get(path).map(|(c, _)| c.offset).unwrap_or(0)
    }
}

/// Read the final log lines with bounded I/O, for a launch that never wrote a ledger.
pub fn log_tail(path: &Path) -> String {
    let read = || -> std::io::Result<String> {
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(file.metadata()?.len().saturating_sub(8192)))?;
        let mut bytes = vec![];
        file.take(8192).read_to_end(&mut bytes)?;
        Ok(String::from_utf8_lossy(&bytes)
            .lines()
            .rev()
            .take(8)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n"))
    };
    read().unwrap_or_default()
}
fn compact_event(v: Value) -> Value {
    let mut out = serde_json::Map::new();
    for key in [
        "type",
        "ts",
        "turn",
        "name",
        "tool",
        "bytes",
        "ok",
        "status",
        "served_model",
        "prompt_tokens",
        "completion_tokens",
        "total_tokens",
        "finish_reason",
    ] {
        if let Some(value) = v.get(key) {
            let value = if let Some(text) = value.as_str() {
                Value::String(text.chars().take(512).collect())
            } else if value.is_number() || value.is_boolean() {
                value.clone()
            } else {
                continue;
            };
            out.insert(key.into(), value);
        }
    }
    Value::Object(out)
}
