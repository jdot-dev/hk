use crate::{
    Config, Error,
    app::*,
    dispatch::{self, DetachedLauncher, UnixSignaller},
    render,
    terminal::Guard,
};
use crossterm::event::{Event, EventStream};
use futures_util::StreamExt;
use hsk_sources::{
    CommandRunner, HttpGet, RealCommandRunner, RealHttpGet, SourceSnapshot,
    codex::CodexReader,
    kanban::KanbanReader,
    omh_dag::OmhDagReader,
    profiles::ProfilesReader,
    retrieval::RetrievalReader,
    routes::RoutesReader,
    runs::{EventTail, ProcLiveness, ProcessLiveness, RunsReader, evidence_paths},
    skills::SkillsReader,
    tmux::TmuxReader,
};
use ratatui::{Terminal, backend::CrosstermBackend};
use std::{
    fs,
    io::{self, IsTerminal, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio_util::sync::CancellationToken;

pub(crate) trait Clock: Send + Sync {
    fn now(&self) -> u64;
}
pub(crate) struct WallClock;
impl Clock for WallClock {
    fn now(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
            .unwrap_or(0)
    }
}
#[derive(Clone)]
pub(crate) struct Backends {
    pub(crate) executable: Option<Arc<dispatch::ExecutableStamp>>,
    pub(crate) environment: hsk_sources::Environment,
    pub(crate) commands: Arc<dyn CommandRunner>,
    pub(crate) http: Arc<dyn HttpGet>,
    pub(crate) liveness: Arc<dyn ProcessLiveness>,
    pub(crate) clock: Arc<dyn Clock>,
}
impl Default for Backends {
    fn default() -> Self {
        Self {
            executable: None,
            environment: Default::default(),
            commands: Arc::new(RealCommandRunner),
            http: Arc::new(RealHttpGet::default()),
            liveness: Arc::new(ProcLiveness),
            clock: Arc::new(WallClock),
        }
    }
}

// Each actor owns precisely one reader/cache. A slow refresh cannot hold another actor's lock.
type RunFingerprint = Vec<(PathBuf, Option<(u64, Option<SystemTime>)>)>;
#[derive(Default)]
pub(crate) struct RunRows {
    rows: std::collections::BTreeMap<String, (RunFingerprint, bool, RunRow)>,
    #[cfg(test)]
    pub(crate) summaries: usize,
}
pub(crate) enum Reader {
    Runs(
        RunsReader,
        std::collections::BTreeMap<String, EventTail>,
        RunRows,
    ),
    Tmux(TmuxReader),
    Kanban(KanbanReader),
    Codex(CodexReader),
    Claude(hsk_sources::claude::ClaudeReader),
    Hermes(hsk_sources::hermes_sessions::HermesSessionsReader),
    Omp(hsk_sources::omp::OmpReader),
    Dags(OmhDagReader),
    Routes(RoutesReader),
    Profiles(ProfilesReader),
    Skills(SkillsReader),
    Boards(hsk_sources::boards::BoardsReader),
    Cron(hsk_sources::CronReader),
    LocalAi(hsk_sources::LocalAiReader),
}
impl Reader {
    pub(crate) fn new(source: Source, config: &Config) -> Self {
        match source {
            Source::Runs => Self::Runs(
                RunsReader::new(&config.sources.runs_root),
                Default::default(),
                RunRows::default(),
            ),
            Source::Tmux => Self::Tmux(TmuxReader::default()),
            Source::Kanban => Self::Kanban(KanbanReader::default()),
            Source::Codex => Self::Codex(CodexReader::default()),
            Source::Claude => Self::Claude(Default::default()),
            Source::Hermes => Self::Hermes(Default::default()),
            Source::Omp => Self::Omp(Default::default()),
            Source::Dags => Self::Dags(OmhDagReader::default()),
            Source::Routes => Self::Routes(RoutesReader::default()),
            Source::Profiles => Self::Profiles(ProfilesReader::default()),
            Source::Skills => Self::Skills(SkillsReader::default()),
            Source::Boards => Self::Boards(Default::default()),
            Source::Cron => Self::Cron(hsk_sources::CronReader::new()),
            Source::LocalAi => Self::LocalAi(hsk_sources::LocalAiReader::new(
                &config.sources.llama_swap_url,
            )),
        }
    }
    pub(crate) fn tick(&mut self, config: &Config, backends: &Backends) -> Vec<Msg> {
        let now = backends.clock.now();
        let c = &config.sources;
        // Private rows are removed here, before run summaries, event tails, activity, counts
        // and the app's caches see them.
        let visibility = hsk_sources::Visibility::new(c);
        let (source, snapshot) = match self {
            Self::Runs(r, tails, cache) => {
                r.max_age_days(c.max_age_days);
                r.visibility(c);
                let mut snapshot = r.refresh(backends.liveness.as_ref(), now);
                visibility.retain(&mut snapshot.items);
                let mut parents =
                    std::collections::BTreeMap::<&str, Vec<&hsk_sources::FleetItem>>::new();
                for item in &snapshot.items {
                    if let Some(parent) = &item.parent {
                        parents.entry(parent).or_default().push(item);
                    }
                }
                let mut runs: Vec<_> = snapshot
                    .items
                    .iter()
                    .filter(|i| i.source == hsk_sources::SourceKind::HskRun)
                    .collect();
                runs.sort_by_key(|i| {
                    (
                        i.state != hsk_sources::ItemState::Running,
                        std::cmp::Reverse(i.updated_ms),
                    )
                });
                let rows = runs
                    .into_iter()
                    .map(|i| {
                        let dir = PathBuf::from(i.key.trim_start_matches("runs:"));
                        let tasks = parents
                            .get(i.key.as_str())
                            .map(Vec::as_slice)
                            .unwrap_or_default();
                        let ids: std::collections::HashSet<_> = tasks
                            .iter()
                            .filter_map(|t| t.key.rsplit_once(":task:").map(|(_, id)| id))
                            .collect();
                        let fingerprint = run_fingerprint(&dir, &ids);
                        if i.state != hsk_sources::ItemState::Running
                            && let Some((old, true, row)) = cache.rows.get(&i.key)
                            && *old == fingerprint
                        {
                            return row.clone();
                        }
                        let summary = hsk_super::summarize_tasks(&dir, &ids);
                        #[cfg(test)]
                        {
                            cache.summaries += 1;
                        }
                        let running = tasks
                            .iter()
                            .filter(|t| t.state == hsk_sources::ItemState::Running)
                            .count();
                        let started = first_started(&dir);
                        let row = RunRow {
                            key: i.key.clone(),
                            dir,
                            title: i.title.clone(),
                            state: i.state,
                            started,
                            counts: RunCounts {
                                tasks: summary.tasks,
                                completed: summary.completed,
                                running,
                                blocked: summary.blocked,
                                done: summary.done,
                                failed: summary.failed,
                                cancelled: summary.cancelled,
                                timed_out: summary.timed_out,
                                budget_exceeded: summary.budget_exceeded,
                                max_turns: summary.max_turns,
                                accepted: summary.accepted,
                                not_accepted: summary.not_accepted,
                                inconclusive: summary.inconclusive,
                                wall_ms: summary.wall_ms,
                                finished: summary.finished,
                            },
                        };
                        cache
                            .rows
                            .insert(i.key.clone(), (fingerprint, summary.finished, row.clone()));
                        row
                    })
                    .collect();
                let mut activity = std::collections::BTreeMap::new();
                for item in snapshot
                    .items
                    .iter()
                    .filter(|i| i.state == hsk_sources::ItemState::Running)
                {
                    if let Some((run, task)) = item
                        .key
                        .strip_prefix("runs:")
                        .and_then(|s| s.rsplit_once(":task:"))
                        && let Some(paths) = evidence_paths(Path::new(run), task)
                    {
                        let events = tails.entry(item.key.clone()).or_default().refresh(
                            &paths.events,
                            512,
                            now,
                        );
                        activity.insert(
                            item.key.clone(),
                            events
                                .items
                                .iter()
                                .filter_map(event_time)
                                .filter(|ts| now.saturating_sub(*ts) < 320_000)
                                .collect(),
                        );
                    }
                }
                let active: std::collections::BTreeSet<_> = snapshot
                    .items
                    .iter()
                    .filter(|i| i.state == hsk_sources::ItemState::Running)
                    .map(|i| &i.key)
                    .collect();
                tails.retain(|key, _| active.contains(key));
                let keys: std::collections::BTreeSet<_> =
                    snapshot.items.iter().map(|i| &i.key).collect();
                cache.rows.retain(|key, _| keys.contains(key));
                return vec![
                    Msg::Activity(activity),
                    Msg::Snapshot(Source::Runs, Snapshot::Fleet(snapshot)),
                    Msg::Runs(rows),
                ];
            }
            Self::Tmux(r) => (
                Source::Tmux,
                Snapshot::Fleet(r.refresh(backends.commands.as_ref(), c, now)),
            ),
            Self::Kanban(r) => (
                Source::Kanban,
                Snapshot::Fleet(r.refresh(backends.commands.as_ref(), c, now)),
            ),
            Self::Codex(r) => {
                let mut s = r.refresh(c, now);
                visibility.retain(&mut s.items);
                return vec![
                    Msg::Snapshot(Source::Codex, Snapshot::Fleet(s)),
                    Msg::Quota(crate::quota_ui::Gauge::live(r.quota().clone(), now)),
                ];
            }
            Self::Claude(r) => (Source::Claude, Snapshot::Fleet(r.refresh(c, now))),
            Self::Hermes(r) => (Source::Hermes, Snapshot::Fleet(r.refresh(c, now))),
            Self::Omp(r) => (Source::Omp, Snapshot::Fleet(r.refresh(c, now))),
            Self::Dags(r) => (Source::Dags, Snapshot::Fleet(r.refresh(c, now))),
            Self::Routes(r) => {
                let http = crate::catalogs::CatalogHttp {
                    inner: backends.http.as_ref(),
                    pricing: Default::default(),
                };
                let snapshot = r.refresh(&http, c, now);
                let mut messages = vec![];
                if snapshot.error.is_none() {
                    messages.push(Msg::Pricing(http.pricing.into_inner().unwrap_or_default()));
                }
                messages.push(Msg::Snapshot(Source::Routes, Snapshot::Routes(snapshot)));
                return messages;
            }
            Self::Profiles(r) => {
                // Private profiles are omitted before their config.yaml is read.
                let snapshot = r.refresh_visible(&c.hermes_home, c, now);
                let mut messages = vec![];
                if snapshot.error.is_none() {
                    let details = snapshot
                        .items
                        .iter()
                        .filter(|p| {
                            !config.exclude_profiles.contains(&p.name)
                                && visibility.allows_profile(&p.name)
                                && p.path
                                    .join("config.yaml")
                                    .canonicalize()
                                    .is_ok_and(|path| !visibility.is_private_path(&path))
                        })
                        .map(|p| {
                            (
                                p.name.clone(),
                                hsk_hermes::profile::load(&p.path.join("config.yaml"))
                                    .map_err(|_| "Profile configuration unavailable".into()),
                            )
                        })
                        .collect();
                    messages.push(Msg::ProfileDetails(details));
                }
                messages.push(Msg::Snapshot(
                    Source::Profiles,
                    Snapshot::Profiles(snapshot),
                ));
                return messages;
            }
            Self::Skills(r) => (Source::Skills, Snapshot::Skills(r.refresh(c, now))),
            Self::Boards(r) => (
                Source::Boards,
                Snapshot::Boards(r.refresh(backends.commands.as_ref(), c, now)),
            ),
            Self::Cron(r) => (
                Source::Cron,
                Snapshot::Fleet(r.refresh_visible(backends.commands.as_ref(), c, now)),
            ),
            Self::LocalAi(r) => {
                let ai = r.refresh(backends.http.as_ref(), backends.commands.as_ref(), now);
                // llama-swap down means the model list is unknown; GPU loss alone is diagnostic.
                let snapshot = SourceSnapshot {
                    items: ai.items.clone(),
                    skipped: ai.skipped,
                    error: ai
                        .models_error
                        .as_ref()
                        .map(|e| format!("llama-swap unavailable: {e}")),
                    fetched_ms: now,
                };
                return vec![
                    Msg::LocalAi(ai),
                    Msg::Snapshot(Source::LocalAi, Snapshot::Fleet(snapshot)),
                ];
            }
        };
        vec![Msg::Snapshot(source, public(snapshot, c))]
    }
}
/// Remove private fleet rows and private board or profile catalog names under `sources`' policy.
pub(crate) fn public(snapshot: Snapshot, sources: &hsk_sources::SourcesConfig) -> Snapshot {
    let visibility = hsk_sources::Visibility::new(sources);
    match snapshot {
        Snapshot::Fleet(mut s) => {
            visibility.retain(&mut s.items);
            Snapshot::Fleet(s)
        }
        Snapshot::Skills(mut s) => {
            s.items.retain(|skill| {
                !visibility.is_private_path(&skill.path) && !visibility.is_private(&skill.name)
            });
            Snapshot::Skills(s)
        }
        Snapshot::Boards(mut s) => {
            s.items.retain(|b| !visibility.is_private(b));
            Snapshot::Boards(s)
        }
        Snapshot::Profiles(mut s) => {
            s.items.retain(|p| !visibility.is_private(&p.name));
            Snapshot::Profiles(s)
        }
        other => other,
    }
}
fn run_fingerprint(dir: &Path, ids: &std::collections::HashSet<&str>) -> RunFingerprint {
    let mut paths = vec![dir.join("run.jsonl")];
    for id in ids {
        let task = dir.join("tasks").join(id);
        paths.push(task.join("spec.json"));
        paths.push(task.join("result.json"));
    }
    paths.sort();
    paths
        .into_iter()
        .map(|p| {
            let stamp = fs::symlink_metadata(&p)
                .ok()
                .map(|m| (m.len(), m.modified().ok()));
            (p, stamp)
        })
        .collect()
}
fn first_started(dir: &Path) -> String {
    use std::io::BufRead;
    fs::File::open(dir.join("run.jsonl"))
        .ok()
        .and_then(|f| io::BufReader::new(f).lines().next())
        .and_then(Result::ok)
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v["ts"].as_str().map(str::to_owned))
        .unwrap_or_else(|| "?".into())
}
fn interval(source: Source, c: &Config) -> Option<Duration> {
    Some(Duration::from_secs(
        match source {
            Source::Runs => c.sources.runs_interval_secs,
            Source::Tmux => c.sources.tmux_interval_secs,
            Source::Kanban => c.sources.kanban_interval_secs,
            Source::Codex => c.sources.codex_interval_secs,
            Source::Claude | Source::Hermes | Source::Omp => c.sources.agent_interval_secs,
            Source::Dags => c.sources.dag_interval_secs,
            Source::Cron => c.sources.cron_interval_secs,
            Source::LocalAi => c.sources.local_ai_interval_secs,
            _ => return None,
        }
        .max(1),
    ))
}
enum RefreshControl {
    Refresh,
    Boards(Vec<String>),
}
struct Refreshers(Vec<(Source, mpsc::Sender<RefreshControl>)>);
impl Refreshers {
    fn start(config: &Config, backends: Backends, tx: UnboundedSender<Msg>) -> Self {
        let mut controls = vec![];
        for source in Source::ALL
            .into_iter()
            .filter(|s| config.enabled_sources.iter().any(|n| n == s.label()))
        {
            let (refresh, control) = mpsc::channel();
            controls.push((source, refresh));
            let mut c = config.clone();
            let b = backends.clone();
            let tx = tx.clone();
            std::thread::spawn(move || {
                let mut reader = Reader::new(source, &c);
                loop {
                    for msg in reader.tick(&c, &b) {
                        if tx.send(msg).is_err() {
                            return;
                        }
                    }
                    let update = match interval(source, &c) {
                        Some(d) => match control.recv_timeout(d) {
                            Ok(update) => update,
                            Err(mpsc::RecvTimeoutError::Timeout) => RefreshControl::Refresh,
                            Err(_) => break,
                        },
                        None => match control.recv() {
                            Ok(update) => update,
                            Err(_) => break,
                        },
                    };
                    if let RefreshControl::Boards(boards) = update {
                        c.sources.boards = boards;
                    }
                }
            });
        }
        Self(controls)
    }
    fn refresh(&self) {
        for (_, s) in &self.0 {
            let _ = s.send(RefreshControl::Refresh);
        }
    }
    fn boards(&self, boards: &[String]) {
        for (source, s) in &self.0 {
            if *source == Source::Kanban {
                let _ = s.send(RefreshControl::Boards(boards.to_vec()));
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn detail(item: &hsk_sources::FleetItem, now: u64) -> Detail {
    detail_with_tail(item, now, &mut EventTail::default(), &Default::default())
}
#[derive(Default)]
struct DetailReader {
    key: Option<String>,
    tail: EventTail,
}
impl DetailReader {
    fn read(
        &mut self,
        item: &hsk_sources::FleetItem,
        now: u64,
        visibility: &hsk_sources::Visibility,
    ) -> Detail {
        if self.key.as_ref() != Some(&item.key) {
            self.key = Some(item.key.clone());
            self.tail = EventTail::default();
        }
        detail_with_tail(item, now, &mut self.tail, visibility)
    }
}
fn detail_with_tail(
    item: &hsk_sources::FleetItem,
    now: u64,
    tail: &mut EventTail,
    visibility: &hsk_sources::Visibility,
) -> Detail {
    if !visibility.allows_item(item) {
        return Detail::default();
    }
    let mut detail = Detail {
        activity: format!(
            "{}\n{:?}\n{}\n{}",
            item.title,
            item.state,
            item.detail,
            item.attention.as_deref().unwrap_or("")
        ),
        evidence: String::new(),
        ..Default::default()
    };
    // Text in a title or activity snippet cannot supply model attribution.
    if matches!(
        item.source,
        hsk_sources::SourceKind::Hermes | hsk_sources::SourceKind::Omp
    ) && let Some(models) = item.model_evidence.as_deref()
    {
        detail.facts.insert("route".into(), models.requested_fact());
        detail.facts.insert("served".into(), models.observed_fact());
        detail.model_mismatch = models.mismatch();
    }
    if item.source == hsk_sources::SourceKind::OmhDag
        && let Some(path) = item.key.strip_prefix("omh_dag:")
    {
        let path = path.split(":node:").next().unwrap_or(path);
        if let Ok(text) = fs::read_to_string(path)
            && let Ok(value) = serde_json::from_str::<serde_json::Value>(&text)
        {
            detail.graph = graph_nodes(&value, visibility);
        }
    }
    if item.source == hsk_sources::SourceKind::HskRun
        && let Some(run) = item.key.strip_prefix("runs:")
        && let Ok(entries) = fs::read_dir(Path::new(run).join("tasks"))
    {
        let mut nodes = vec![];
        for entry in entries.flatten() {
            let path = entry.path().join("spec.json");
            if !visibility.is_private(&entry.file_name().to_string_lossy())
                && entry.file_type().is_ok_and(|kind| kind.is_dir())
                && fs::symlink_metadata(&path).is_ok_and(|m| m.is_file())
                && let Ok(spec) = read_json(&path)
                && visibility.allows_record(&spec)
                && let Some(id) = spec["id"].as_str()
            {
                nodes.push(crate::graph::Node {
                    id: id.into(),
                    depends: spec["depends_on"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|d| d.as_str().map(str::to_owned))
                        .collect(),
                    state: hsk_sources::ItemState::Waiting,
                });
            }
        }
        retain_public_edges(&mut nodes);
        nodes.sort_by(|a, b| a.id.cmp(&b.id));
        if nodes.iter().any(|n| !n.depends.is_empty()) {
            detail.graph = nodes;
        }
    }
    if let Some((run, task)) = item
        .key
        .strip_prefix("runs:")
        .and_then(|s| s.rsplit_once(":task:"))
        && let Some(paths) = evidence_paths(Path::new(run), task)
    {
        let events = tail.refresh(&paths.events, 30, now);
        detail.activity = events
            .items
            .iter()
            .map(event_line)
            .collect::<Vec<_>>()
            .join("\n");
        detail.event_times = events.items.iter().filter_map(event_time).collect();
        let mut served = Vec::new();
        for event in &events.items {
            if let Some(model) = event["served_model"].as_str()
                && !served.iter().any(|m| m == model)
            {
                served.push(model.to_owned());
            }
        }
        if let Ok(v) = read_json(&paths.result) {
            detail.accepted = v["accepted"].as_bool();
            if let Some(models) = v["served_models"].as_array() {
                served = models
                    .iter()
                    .filter_map(|m| m.as_str().map(str::to_owned))
                    .collect();
            }
            for (key, value) in [
                ("turns", v["turns"].to_string()),
                ("tokens", v["usage"]["total_tokens"].to_string()),
                ("started", v["started_at"].as_str().unwrap_or("?").into()),
                (
                    "wall",
                    v["wall_ms"]
                        .as_u64()
                        .map(crate::theme::age)
                        .unwrap_or_else(|| "?".into()),
                ),
            ] {
                detail.facts.insert(key.into(), value);
            }
        }
        let spec_path = Path::new(run).join("tasks").join(task).join("spec.json");
        if let Ok(text) = fs::read_to_string(spec_path)
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
        {
            if let Some(workdir) = v["workdir"].as_str() {
                detail.facts.insert("workdir".into(), workdir.into());
            }
            if let Some(route) = v["route"]["model"].as_str() {
                detail.facts.insert("route".into(), route.into());
            }
        }
        detail.multiple_models = served.len() > 1;
        if let Ok(v) = read_json(&paths.result.with_file_name("acceptance.json"))
            && let Ok(report) = serde_json::from_value::<hsk_types::AcceptanceReport>(v)
        {
            detail.checks = report.checks;
        }
        detail.model_mismatch = detail
            .facts
            .get("route")
            .is_some_and(|route| served.iter().any(|m| m != route));
        detail.facts.insert(
            "served".into(),
            if served.is_empty() {
                "?".into()
            } else {
                served.join(", ")
            },
        );
        detail.evidence = format!(
            "{}\n{}\n{}",
            read_bounded(&paths.result, false),
            read_bounded(&paths.receipt, false),
            read_bounded(&paths.worker_log, true)
        );
    }
    detail
}
fn read_bounded(path: &Path, tail: bool) -> String {
    let read = || -> io::Result<String> {
        let mut f = fs::File::open(path)?;
        if tail {
            let len = f.metadata()?.len();
            f.seek(SeekFrom::Start(len.saturating_sub(8192)))?;
        }
        let mut bytes = vec![];
        f.take(if tail { 8192 } else { 4 * 1024 * 1024 + 1 })
            .read_to_end(&mut bytes)?;
        if !tail && bytes.len() > 4 * 1024 * 1024 {
            return Err(io::Error::other("JSON exceeds 4 MiB"));
        }
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if !tail && let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
            return Ok(if let Some(s) = v["final_text"].as_str() {
                s.into()
            } else {
                v.as_object()
                    .map(|fields| {
                        fields
                            .iter()
                            .map(|(k, v)| {
                                let value = v
                                    .as_str()
                                    .map(str::to_owned)
                                    .unwrap_or_else(|| v.to_string());
                                format!(
                                    "{k}: {}",
                                    if k.ends_with("sha256") {
                                        value.chars().take(12).collect()
                                    } else {
                                        value
                                    }
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_else(|| v.to_string())
            });
        }
        Ok(text)
    };
    let text = read().unwrap_or_else(|_| "(not available yet or exceeds 4 MiB)".into());
    clip(&text, 8192).into()
}
fn clip(text: &str, limit: usize) -> &str {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}
fn read_json(path: &Path) -> io::Result<serde_json::Value> {
    let f = fs::File::open(path)?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::other("not a regular JSON file"));
    }
    let mut bytes = vec![];
    f.take(4 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 4 * 1024 * 1024 {
        return Err(io::Error::other("JSON exceeds 4 MiB"));
    }
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

pub(crate) async fn plan(
    config: Config,
    environment: hsk_sources::Environment,
    request: crate::composer::PlanRequest,
) -> Result<(ModelResult, hsk_plan::RouteRecord), String> {
    crate::composer::plan(config, environment, request)
        .await
        .map(|planned| {
            (
                match planned.result {
                    crate::composer::PlanResult::Prompt(p) => ModelResult::Prompt(p.prompt),
                    crate::composer::PlanResult::Dag(d) => ModelResult::Dag(d),
                },
                planned.route,
            )
        })
        .map_err(|e| e.to_string())
}

struct Effects {
    model: Option<tokio::task::JoinHandle<()>>,
    detail: Option<tokio::task::JoinHandle<()>>,
    detail_reader: Arc<std::sync::Mutex<DetailReader>>,
    /// Latest selection requested while a detail job ran; launched when that job finishes.
    queued_detail: Option<hsk_sources::FleetItem>,
    config: Config,
    backends: Backends,
    tx: UnboundedSender<Msg>,
    refreshers: Refreshers,
}
impl Effects {
    fn apply(&mut self, effects: Vec<Effect>) {
        // Called on every frame tick, so a queued selection waits at most one frame after its predecessor.
        if self.detail.as_ref().is_none_or(|job| job.is_finished())
            && let Some(item) = self.queued_detail.take()
        {
            self.launch_detail(item);
        }
        for effect in effects {
            let tx = self.tx.clone();
            let config = self.config.clone();
            let b = self.backends.clone();
            match effect {
                Effect::BoardsChanged(boards) => {
                    self.config.sources.boards = boards.clone();
                    self.refreshers.boards(&boards);
                }
                Effect::SaveBoards(boards) => {
                    tokio::task::spawn_blocking(move || {
                        let result = config
                            .path
                            .as_ref()
                            .map(|p| crate::config::save_boards(p, &boards))
                            .unwrap_or(Ok(()));
                        let _ =
                            tx.send(Msg::BoardsSaved(boards, result.map_err(|e| e.to_string())));
                    });
                }
                Effect::SaveRoute { setting, route } => {
                    tokio::task::spawn_blocking(move || {
                        let result = config
                            .path
                            .as_ref()
                            .map(|p| crate::config::save_route(p, setting.name(), &route))
                            .unwrap_or(Ok(()));
                        let _ = tx.send(Msg::RouteSaved(
                            setting,
                            route,
                            result.map_err(|e| e.to_string()),
                        ));
                    });
                }
                Effect::Probe(mut route, approved) => {
                    tokio::spawn(async move {
                        let c = config.sources.clone();
                        let check = route.model_route();
                        let http = b.http.clone();
                        let verified = tokio::task::spawn_blocking(move || {
                            hsk_sources::routes::validate_fresh(http.as_ref(), &c, &[check], 0)
                        })
                        .await;
                        match verified {
                            Ok(Ok(costs)) => route.cost = costs[0],
                            _ => {
                                let _ = tx.send(Msg::Probed(hsk_sources::routes::ProbeResult {
                                    id: route.id,
                                    error: Some("fresh route validation failed".into()),
                                    latency_ms: 0,
                                    served_model: None,
                                }));
                                return;
                            }
                        }
                        if matches!(
                            hsk_sources::routes::request_gate(
                                hsk_sources::routes::RequestAction::Probe,
                                &route.id,
                                route.cost,
                                approved,
                                false
                            ),
                            hsk_sources::routes::Gate::Confirm(_)
                        ) {
                            let _ = tx
                                .send(Msg::RequestApproval(Box::new(Effect::Probe(route, false))));
                            return;
                        }
                        let _ = tx.send(Msg::Probed(
                            hsk_sources::routes::probe(&route, &b.environment, approved).await,
                        ));
                    });
                }
                Effect::Prepare {
                    id,
                    purpose,
                    request,
                } => {
                    self.model = Some(tokio::spawn(async move {
                        let tx_cost = tx.clone();
                        let purpose_check = purpose.clone();
                        let result = tokio::task::spawn_blocking(move || {
                            let purpose = purpose_check;
                            let specs = request.build().map_err(|e| e.to_string())?;
                            let profile = matches!(
                                &purpose,
                                PreparePurpose::Confirm {
                                    target: dispatch::Target::Hermes { provider: None, .. },
                                    ..
                                }
                            );
                            if matches!(purpose, PreparePurpose::Confirm { .. }) {
                                let routes: Vec<_> = dispatch::model_routes(&specs, !profile);
                                let costs = hsk_sources::routes::validate_fresh(
                                    b.http.as_ref(),
                                    &config.sources,
                                    &routes,
                                    b.clock.now(),
                                )
                                .map_err(|e| e.to_string())?;
                                let _ = tx_cost.send(Msg::DispatchCosts(
                                    id,
                                    routes
                                        .into_iter()
                                        .zip(costs)
                                        .map(|(r, c)| (r.model, c))
                                        .collect(),
                                ));
                            }
                            Ok(specs)
                        })
                        .await
                        .unwrap_or_else(|_| Err("spec validation job failed".into()));
                        let _ = tx.send(Msg::Prepared(id, purpose, result));
                    }));
                }
                Effect::Refresh => self.refreshers.refresh(),
                Effect::CancelModel => {
                    if let Some(job) = self.model.take() {
                        job.abort();
                    }
                }
                Effect::Plan {
                    id,
                    dag,
                    mut route,
                    mut fallbacks,
                    intent,
                    context,
                    approved,
                } => {
                    self.model = Some(tokio::spawn(async move {
                        let c = config.sources.clone();
                        let environment = b.environment.clone();
                        // Every entry of the chain is validated against the fresh catalog.
                        let checks: Vec<_> = std::iter::once(&route)
                            .chain(&fallbacks)
                            .map(|r| r.model_route())
                            .collect();
                        let verified = tokio::task::spawn_blocking(move || {
                            hsk_sources::routes::validate_fresh(
                                b.http.as_ref(),
                                &c,
                                &checks,
                                b.clock.now(),
                            )
                        })
                        .await;
                        let result = match verified {
                            Ok(Ok(costs)) => {
                                // An approval covers only entries the user saw as paid or unknown.
                                let gated = |cost| crate::composer::needs_confirmation(cost);
                                let mut reconfirm = false;
                                for (entry, cost) in
                                    std::iter::once(&mut route).chain(&mut fallbacks).zip(costs)
                                {
                                    reconfirm |= gated(cost) && !(approved && gated(entry.cost));
                                    entry.cost = cost;
                                }
                                if reconfirm {
                                    let _ = tx.send(Msg::RequestApproval(Box::new(Effect::Plan {
                                        id,
                                        dag,
                                        route,
                                        fallbacks,
                                        intent,
                                        context,
                                        approved: false,
                                    })));
                                    return;
                                }
                                let request = crate::composer::PlanRequest {
                                    dag,
                                    route,
                                    fallbacks,
                                    intent,
                                    context,
                                    approved,
                                    deadline: None,
                                };
                                match plan(config, environment, request).await {
                                    Ok((result, record)) => {
                                        let _ = tx.send(Msg::PlanRoute(id, record));
                                        Ok(result)
                                    }
                                    Err(e) => Err(e),
                                }
                            }
                            Ok(Err(e)) => Err(e.to_string()),
                            Err(_) => Err("catalog validation job failed".into()),
                        };
                        let _ = tx.send(Msg::Planned(id, result));
                    }));
                }
                Effect::Retrieve {
                    id,
                    query,
                    collection,
                } => {
                    self.model = Some(tokio::spawn(async move {
                        let label = if collection.is_empty() {
                            "all collections".into()
                        } else {
                            collection.clone()
                        };
                        let result = tokio::task::spawn_blocking(move || {
                            RetrievalReader::default().search(
                                b.commands.as_ref(),
                                &config.sources,
                                &query,
                                (!collection.is_empty()).then_some(collection.as_str()),
                                b.clock.now(),
                            )
                        })
                        .await;
                        let snapshot = result.unwrap_or_else(|_| SourceSnapshot {
                            error: Some("retrieval job failed".into()),
                            ..Default::default()
                        });
                        let _ = tx.send(Msg::Retrieved(id, label, snapshot));
                    }));
                }
                Effect::Details(item) => {
                    if self.detail.as_ref().is_some_and(|job| !job.is_finished()) {
                        // The blocking read cannot be aborted; keep only the newest request.
                        self.queued_detail = Some(item);
                    } else {
                        self.queued_detail = None;
                        self.launch_detail(item);
                    }
                }
                Effect::Dispatch {
                    specs,
                    target,
                    now,
                    yes_paid,
                } => {
                    tokio::task::spawn_blocking(move || {
                        let result = b
                            .executable
                            .as_ref()
                            .ok_or_else(|| {
                                Error::Invalid(
                                    "hsk executable identity unavailable; restart the TUI".into(),
                                )
                            })
                            .and_then(|stamp| {
                                stamp.validate()?;
                                let program = stamp.path.clone();
                                dispatch::dispatch_with_attempts(
                                    &program,
                                    &config.sources.runs_root,
                                    &specs,
                                    &target,
                                    config.concurrency,
                                    now,
                                    &dispatch::CheckedLauncher {
                                        executable: stamp,
                                        inner: &DetachedLauncher {
                                            environment: b.environment.clone(),
                                        },
                                    },
                                    b.http.as_ref(),
                                    &config.sources,
                                    yes_paid,
                                    config.max_attempts,
                                )
                            });
                        let _ = tx.send(Msg::Launched(result.map_err(|e| e.to_string())));
                    });
                }
                Effect::CancelRun(dir) => {
                    tokio::task::spawn_blocking(move || {
                        let result =
                            dispatch::cancel_run(&dir, b.liveness.as_ref(), &UnixSignaller);
                        let _ = tx.send(match result {
                            Ok(()) => Msg::Notice("SIGTERM sent to matching supervisor".into()),
                            Err(e) => Msg::ErrorNotice(e.to_string()),
                        });
                    });
                }
                Effect::OpenTmux(target) => {
                    tokio::task::spawn_blocking(move || {
                        if let Err(e) = crate::jump::switch(b.commands.as_ref(), &config, &target) {
                            let _ = tx.send(Msg::ErrorNotice(e));
                        }
                    });
                }
                Effect::SaveAttention(save) => {
                    tokio::task::spawn_blocking(move || {
                        if let Err(e) = save.run() {
                            let _ = tx.send(Msg::ErrorNotice(e));
                        }
                    });
                }
            }
        }
    }
}
impl Effects {
    fn launch_detail(&mut self, item: hsk_sources::FleetItem) {
        // Details read evidence, DAG and spec files; a private row never gets that far.
        let visibility = hsk_sources::Visibility::new(&self.config.sources);
        if !visibility.allows_item(&item) {
            return;
        }
        let reader = self.detail_reader.clone();
        let tx = self.tx.clone();
        let b = self.backends.clone();
        self.detail = Some(tokio::spawn(async move {
            let key = item.key.clone();
            let result = tokio::task::spawn_blocking(move || {
                reader.lock().unwrap_or_else(|e| e.into_inner()).read(
                    &item,
                    b.clock.now(),
                    &visibility,
                )
            })
            .await;
            if let Ok(result) = result {
                let _ = tx.send(Msg::Details(key, result));
            }
        }));
    }
}
impl Drop for Effects {
    fn drop(&mut self) {
        if let Some(j) = self.model.take() {
            j.abort();
        }
        if let Some(j) = self.detail.take() {
            j.abort();
        }
    }
}

pub(crate) fn text_frame(app: &App, width: u16, height: u16) -> io::Result<String> {
    let terminal = crate::snapshot::draw(width, height, |f| render::draw(f, app));
    let b = terminal.backend().buffer();
    Ok((0..height)
        .map(|y| {
            use unicode_width::UnicodeWidthStr;
            let mut text = String::new();
            let mut x = 0;
            while x < width {
                let symbol = b[(x, y)].symbol();
                text.push_str(symbol);
                x += symbol.width().max(1) as u16;
            }
            text.trim_end().to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n"))
}
/// Placeholder for a source whose first snapshot missed the one-shot deadline, so it renders stale.
fn missed_snapshot(source: Source, now: u64, wait: Duration) -> Msg {
    let error = Some(format!("no snapshot within {}ms", wait.as_millis()));
    let snapshot = match source {
        Source::Routes => Snapshot::Routes(SourceSnapshot {
            error,
            fetched_ms: now,
            ..Default::default()
        }),
        Source::Profiles => Snapshot::Profiles(SourceSnapshot {
            error,
            fetched_ms: now,
            ..Default::default()
        }),
        Source::Skills => Snapshot::Skills(SourceSnapshot {
            error,
            fetched_ms: now,
            ..Default::default()
        }),
        Source::Boards => Snapshot::Boards(SourceSnapshot {
            error,
            fetched_ms: now,
            ..Default::default()
        }),
        _ => Snapshot::Fleet(SourceSnapshot {
            error,
            fetched_ms: now,
            ..Default::default()
        }),
    };
    Msg::Snapshot(source, snapshot)
}
/// Wait up to `wait` in total for the first poll of every enabled source, then build the app.
///
/// Each source polls on a detached thread, so a hung backend can neither block the render nor
/// hold the process open at exit; a source that misses the deadline is recorded with an error.
pub(crate) async fn snapshot_app(config: Config, backends: Backends, workdir: PathBuf) -> App {
    let wait = Duration::from_millis(config.once_wait_ms);
    let mut app = App::new(config.clone(), workdir, backends.clock.now());
    app.attention = crate::attention::Attention::load(&config.attention_state);
    let (tx, mut rx) = unbounded_channel();
    let mut pending = std::collections::BTreeSet::new();
    for source in Source::ALL
        .into_iter()
        .filter(|s| config.enabled_sources.iter().any(|n| n == s.label()))
    {
        let c = config.clone();
        let b = backends.clone();
        let tx = tx.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("hsk-once-{}", source.label()))
            .spawn(move || {
                // A send fails only after the deadline dropped the receiver; the result is moot.
                let _ = tx.send((source, Reader::new(source, &c).tick(&c, &b)));
            });
        if spawned.is_ok() {
            pending.insert(source);
        } else {
            app.update(missed_snapshot(source, backends.clock.now(), wait));
        }
    }
    drop(tx);
    let deadline = tokio::time::Instant::now() + wait;
    while !pending.is_empty() {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some((source, messages))) => {
                pending.remove(&source);
                for msg in messages {
                    app.update(msg);
                }
            }
            // Every sender is gone (a polling thread panicked) or the deadline passed.
            Ok(None) | Err(_) => break,
        }
    }
    let now = backends.clock.now();
    for source in pending {
        app.update(missed_snapshot(source, now, wait));
    }
    // A one-shot initial load has no user viewport to retain across completion order.
    app.selected = 0;
    app.fleet_scroll = 0;
    if let Some(i) = app.visible.get(app.selected) {
        let item = i.clone();
        let now = app.now;
        let visibility = hsk_sources::Visibility::new(&app.config.sources);
        if let Ok(d) = tokio::task::spawn_blocking(move || {
            detail_with_tail(&item, now, &mut EventTail::default(), &visibility)
        })
        .await
        {
            app.update(Msg::Details(i.key.clone(), d));
        }
    }
    app
}
/// The default Fleet one-shot output; production reaches it through `once_screen`.
#[cfg(test)]
pub(crate) async fn once(
    config: Config,
    backends: Backends,
    workdir: PathBuf,
) -> Result<String, Error> {
    once_screen(config, backends, workdir, StartScreen::Fleet, (120, 36)).await
}
/// One frame of the requested screen; Needs you appends its bounded plain-text listing.
pub(crate) async fn once_screen(
    config: Config,
    backends: Backends,
    workdir: PathBuf,
    start: StartScreen,
    (width, height): (u16, u16),
) -> Result<String, Error> {
    let mut app = snapshot_app(config, backends, workdir).await;
    start.apply(&mut app);
    app.update(Msg::Resize(width, height));
    let mut output = text_frame(&app, width, height)?;
    if start == StartScreen::NeedsYou {
        output.push('\n');
        output.push_str(&app.needs_view().report(app.now));
        return Ok(output);
    }
    output.push_str("\nSources (count; Unknown):\n");
    for source in Source::ALL
        .into_iter()
        .filter(|s| app.config.enabled_sources.iter().any(|n| n == s.label()))
    {
        let unknown = app
            .fleet
            .get(&source)
            .into_iter()
            .flatten()
            .filter(|i| i.state == hsk_sources::ItemState::Unknown)
            .count();
        output.push_str(&format!(
            "{}; Unknown: {}\n",
            app.source_summary(source),
            unknown
        ));
    }
    for error in app.route_errors.values() {
        output.push_str(&format!("Invalid configured route: {error}\n"));
    }
    Ok(output)
}

/// Run the cockpit on the existing Tokio runtime, or print one fleet frame without a TTY.
pub async fn run(config_path: Option<PathBuf>, once_only: bool) -> Result<(), Error> {
    run_with_style(config_path, once_only, None, false).await
}
/// Screen shown first by the interactive cockpit and by one-shot output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StartScreen {
    /// The fleet overview (the default).
    #[default]
    Fleet,
    /// Compose a task or a DAG.
    Compose,
    /// The route catalog.
    Catalogs,
    /// The profile catalog.
    Profiles,
    /// The skill catalog.
    Skills,
    /// The board catalog.
    Boards,
    /// Run history and task progress.
    Runs,
    /// Explicit owner-attention evidence with source coverage.
    NeedsYou,
}
impl std::str::FromStr for StartScreen {
    type Err = Error;
    fn from_str(name: &str) -> Result<Self, Error> {
        Ok(match name {
            "fleet" | "fleet-dense" | "fleet-acceptance" => Self::Fleet,
            "compose" | "compose-dag9" => Self::Compose,
            "catalogs" | "catalogs-routes" => Self::Catalogs,
            "catalogs-profiles" => Self::Profiles,
            "catalogs-skills" => Self::Skills,
            "catalogs-boards" => Self::Boards,
            "runs" => Self::Runs,
            "needs-you" => Self::NeedsYou,
            _ => return Err(Error::Invalid("unknown screen".into())),
        })
    }
}
impl StartScreen {
    pub(crate) fn apply(self, app: &mut App) {
        app.screen = match self {
            Self::Fleet => Screen::Fleet,
            Self::Compose => Screen::Compose,
            Self::Runs => Screen::Runs,
            Self::NeedsYou => Screen::NeedsYou,
            _ => Screen::Catalogs,
        };
        app.catalog = match self {
            Self::Profiles => 1,
            Self::Skills => 2,
            Self::Boards => 3,
            _ => 0,
        };
    }
}
/// Run with optional presentation overrides.
pub async fn run_with_style(
    config_path: Option<PathBuf>,
    once_only: bool,
    theme: Option<String>,
    ascii: bool,
) -> Result<(), Error> {
    run_with_screen(config_path, once_only, theme, ascii, StartScreen::Fleet).await
}
/// Run with presentation overrides, opening on `start` interactively or in one-shot output.
pub async fn run_with_screen(
    config_path: Option<PathBuf>,
    once_only: bool,
    theme: Option<String>,
    ascii: bool,
    start: StartScreen,
) -> Result<(), Error> {
    run_sized(config_path, once_only, theme, ascii, start, (120, 36)).await
}
/// Use the specified size for text snapshots. Interactive sessions track the terminal.
pub async fn run_sized(
    config_path: Option<PathBuf>,
    once_only: bool,
    theme: Option<String>,
    ascii: bool,
    start: StartScreen,
    size: (u16, u16),
) -> Result<(), Error> {
    crate::snapshot::check_size(size)?;
    let environment = hsk_sources::Environment::capture();
    let startup = crate::RuntimeConfig::from_environment(&environment);
    let mut config = Config::load(
        &config_path.unwrap_or_else(|| startup.config_path()),
        startup,
    )?;
    if let Some(theme) = theme {
        if !crate::theme::NAMES.contains(&theme.as_str()) {
            return Err(Error::Invalid("unknown theme".into()));
        }
        config.theme = theme;
    }
    if ascii {
        config.glyphs = "ascii".into();
    }
    let environment = config.environment(environment)?;
    let config = config.with_environment_fallbacks(&environment);
    if let Some(warning) = hsk_sources::visibility::personal_prefix_warning(&config.sources) {
        eprintln!("hsk: warning: {warning}");
    }
    let backends = Backends {
        executable: Some(Arc::new(dispatch::ExecutableStamp::capture(
            &std::env::current_exe()?,
        )?)),
        http: Arc::new(RealHttpGet {
            environment: environment.clone(),
        }),
        environment,
        ..Backends::default()
    };
    let cwd = std::env::current_dir()?;
    if once_only || !io::stdout().is_terminal() {
        println!("{}", once_screen(config, backends, cwd, start, size).await?);
        return Ok(());
    }
    let cancel = CancellationToken::new();
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    let mut sigquit = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::quit())?;
    let stop = cancel.clone();
    let signals = tokio::spawn(async move {
        tokio::select! { _ = sigint.recv() => {}, _ = sigterm.recv() => {}, _ = sighup.recv() => {}, _ = sigquit.recv() => {} }
        stop.cancel();
    });
    let panic_signal = crate::terminal::PanicSignal {
        cancel: cancel.clone(),
        ..Default::default()
    };
    let result = async {
        let _guard = Guard::enter(panic_signal.clone())?;
        let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
        let mut app = App::new(config.clone(), cwd, backends.clock.now());
        app.attention = crate::attention::Attention::load(&config.attention_state);
        start.apply(&mut app);
        let (tx, mut rx) = unbounded_channel();
        let refreshers = Refreshers::start(&config, backends.clone(), tx.clone());
        let mut effects = Effects { model: None, detail: None, detail_reader: Default::default(), queued_detail: None, config, backends: backends.clone(), tx, refreshers };
        let mut events = EventStream::new();
        let mut targets = crate::pointer::Map::default();
        let mut mouse_enabled = true;
        let mut frames = tokio::time::interval(Duration::from_millis(50));
        frames.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut dirty = true;
        let mut last_draw = 0;
        app.update(Msg::Resize(terminal.size()?.width, terminal.size()?.height));
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = frames.tick() => {
                    let now = backends.clock.now();
                    let animation = !app.theme.reduce_motion && (app.compose.busy.is_some() || app.visible.iter().any(|i|i.state==hsk_sources::ItemState::Running) || app.freshness.len()<app.config.enabled_sources.len());
                    let fading = !app.theme.reduce_motion && (now.saturating_sub(app.selection_at)<150 || last_draw < app.selection_at.saturating_add(150));
                    let expired = !app.notice.is_empty() && !app.notice_error && now.saturating_sub(app.notice_at)>=2000;
                    effects.apply(app.update(Msg::Tick(now)));
                    if dirty || fading || expired || now/1000 != last_draw/1000 || (animation && now/250 != last_draw/250) {
                        panic_signal.draw(|| terminal.draw(|f| render::paint(f, &app, &mut targets)).map(|_| ()))?;
                        if let Some(limit) = targets.scroll_limit { app.compose.scroll = app.compose.scroll.min(limit); }
                        dirty=false; last_draw=now;
                    }
                },
                message = rx.recv() => if let Some(message) = message { effects.apply(app.update(message)); dirty=true; },
                event = events.next() => match event {
                    Some(Ok(Event::Key(key))) if key.code == crossterm::event::KeyCode::F(4) && key.kind == crossterm::event::KeyEventKind::Press => {
                        mouse_enabled = !mouse_enabled;
                        panic_signal.draw(|| Guard::mouse(mouse_enabled))?;
                        let notice = if mouse_enabled { "Mouse on" } else { "Mouse off   F4 to restore clicks" };
                        app.update(Msg::Notice(notice.into()));
                        dirty = true;
                    },
                    Some(Ok(Event::Key(key))) => {effects.apply(app.update(Msg::Key(key)));dirty=true;},
                    Some(Ok(Event::Paste(text))) => {effects.apply(app.update(Msg::Paste(text)));dirty=true;},
                    Some(Ok(Event::Mouse(mouse))) if mouse_enabled => if let Some(msg) = targets.event(mouse, &app) {
                        effects.apply(app.update(msg));dirty=true;
                    },
                    Some(Ok(Event::Resize(w,h))) => {app.update(Msg::Resize(w,h));dirty=true;},
                    Some(Ok(_)) => {},
                    Some(Err(e)) => return Err(Error::Io(e)),
                    None => break,
                }
            }
            if app.quit { break; }
        }
        Ok(())
    }.await;
    signals.abort();
    panic_signal.finish()?;
    result
}

fn event_time(v: &serde_json::Value) -> Option<u64> {
    v["ts"]
        .as_str()
        .and_then(|s| hsk_hermes::time::iso_to_millis(s).ok())
        .and_then(|n| u64::try_from(n).ok())
        .or_else(|| v["ts"].as_u64())
}
fn event_line(v: &serde_json::Value) -> String {
    let ts = v["ts"]
        .as_str()
        .and_then(|s| s.get(11..19))
        .unwrap_or("--:--:--");
    let kind = v["type"].as_str().unwrap_or("event");
    let category = if kind.starts_with("tool") {
        "tool"
    } else if kind.starts_with("model") {
        "model"
    } else {
        "state"
    };
    let text = if let Some(tool) = v["tool"].as_str() {
        format!(
            "{tool}  {}  {:.1} kB",
            if v["ok"].as_bool() == Some(false) {
                "failed"
            } else {
                "ok"
            },
            v["bytes"].as_u64().unwrap_or(0) as f64 / 1000.0
        )
    } else {
        format!(
            "{kind}  {}",
            v["finish_reason"]
                .as_str()
                .or_else(|| v["status"].as_str())
                .unwrap_or("")
        )
    };
    format!("{ts}  {category:6} {text}")
}
fn graph_nodes(
    v: &serde_json::Value,
    visibility: &hsk_sources::Visibility,
) -> Vec<crate::graph::Node> {
    let nodes: Vec<(&str, &serde_json::Value)> = match &v["nodes"] {
        serde_json::Value::Array(a) => a.iter().map(|v| ("", v)).collect(),
        serde_json::Value::Object(o) => o.iter().map(|(k, v)| (k.as_str(), v)).collect(),
        _ => vec![],
    };
    let mut graph = nodes
        .into_iter()
        .filter(|(key, n)| !visibility.is_private(key) && visibility.allows_record(n))
        .map(|(key, n)| {
            let state = hsk_sources::omh_dag::node_state(n);
            crate::graph::Node {
                id: n["id"].as_str().unwrap_or(key).into(),
                depends: n["depends_on"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|d| d.as_str().map(str::to_owned))
                    .collect(),
                state,
            }
        })
        .collect::<Vec<_>>();
    retain_public_edges(&mut graph);
    graph
}

fn retain_public_edges(nodes: &mut [crate::graph::Node]) {
    let ids: std::collections::HashSet<_> = nodes.iter().map(|n| n.id.clone()).collect();
    for node in nodes {
        node.depends.retain(|id| ids.contains(id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hsk_sources::{CommandOutput, SourceError};
    use std::sync::{Condvar, Mutex};

    #[test]
    fn graph_hides_private_nodes_and_public_edges_to_them() {
        let value = serde_json::json!({"nodes": [
            {"id":"a","depends_on":["b","Legal-example","opaque"]},
            {"id":"b"}, {"id":"Legal-example"}, {"id":"opaque","profile":"Example-Person-example"}
        ]});
        let policy = hsk_sources::Visibility::new(&hsk_sources::SourcesConfig {
            private_prefixes: vec!["example-person".into()],
            ..Default::default()
        });
        let nodes = graph_nodes(&value, &policy);
        assert_eq!(
            nodes.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(nodes[0].depends, ["b"]);
    }

    #[tokio::test]
    async fn board_changes_reach_live_refresher_and_never_query_excluded() {
        let commands = Arc::new(hsk_sources::FakeCommandRunner::new([
            Ok(CommandOutput {
                stdout: b"[]".to_vec(),
                ..Default::default()
            }),
            Ok(CommandOutput {
                stdout: b"[]".to_vec(),
                ..Default::default()
            }),
        ]));
        let mut config = Config {
            enabled_sources: vec!["kanban".into()],
            ..Default::default()
        };
        config.sources.boards = vec!["default".into(), "legal".into()];
        let backends = Backends {
            commands: commands.clone(),
            ..Default::default()
        };
        let (tx, mut rx) = unbounded_channel();
        let refreshers = Refreshers::start(&config, backends, tx);
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        refreshers.boards(&["engineering".into(), "legal".into()]);
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            commands
                .calls()
                .iter()
                .map(|c| c.args.clone())
                .collect::<Vec<_>>(),
            [
                vec!["kanban", "--board", "default", "list", "--json"],
                vec!["kanban", "--board", "engineering", "list", "--json"],
            ]
        );
        drop(refreshers);
    }
    #[tokio::test]
    async fn blocked_kanban_does_not_delay_other_sources_or_frames() {
        struct Slow {
            released: Arc<(Mutex<bool>, Condvar)>,
        }
        impl CommandRunner for Slow {
            fn run(
                &self,
                program: &str,
                _: &[&str],
                _: Duration,
            ) -> Result<CommandOutput, SourceError> {
                if program == "hermes" {
                    let (lock, wake) = &*self.released;
                    let released = lock.lock().unwrap();
                    drop(wake.wait_while(released, |r| !*r).unwrap());
                }
                Ok(CommandOutput {
                    status: 0,
                    stdout: if program == "tmux" {
                        b"dev:0.0|Independent pane|editor|123|0\n".to_vec()
                    } else {
                        b"[]".to_vec()
                    },
                    stderr: vec![],
                })
            }
        }
        // Release even if an assertion unwinds, so the test cannot strand a polling thread.
        struct Release(Arc<(Mutex<bool>, Condvar)>);
        impl Drop for Release {
            fn drop(&mut self) {
                let (lock, wake) = &*self.0;
                *lock.lock().unwrap() = true;
                wake.notify_all();
            }
        }
        let shared = Arc::new((Mutex::new(false), Condvar::new()));
        let _release = Release(shared.clone());
        let c = Config {
            enabled_sources: vec!["tmux".into(), "kanban".into()],
            ..Default::default()
        };
        let b = Backends {
            commands: Arc::new(Slow { released: shared }),
            ..Backends::default()
        };
        let (tx, mut rx) = unbounded_channel();
        let refreshers = Refreshers::start(&c, b, tx);
        let mut app = App::new(c, PathBuf::from("/fixture"), 0);
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let msg = rx.recv().await.unwrap();
                let done = matches!(&msg, Msg::Snapshot(Source::Tmux, _));
                app.update(msg);
                if done {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(
            text_frame(&app, 120, 36)
                .unwrap()
                .contains("Independent pane")
        );
        assert!(!app.freshness.contains_key(&Source::Kanban));
        drop(refreshers);
    }
    #[tokio::test]
    async fn esc_effect_aborts_inflight_mock_request() {
        let temp = tempfile::tempdir().unwrap();
        let mock = hsk_mock::MockServer::start(hsk_mock::MockConfig {
            latency_ms: 10000,
            ..Default::default()
        })
        .await
        .unwrap();
        let mut config = Config {
            policy_dir: temp.path().join("policy"),
            enabled_sources: vec![],
            ..Default::default()
        };
        config.sources.router_url = mock.base_url().into();
        config.sources.router_key_env.clear();
        let (tx, mut rx) = unbounded_channel();
        let mut effects = Effects {
            model: None,
            detail: None,
            detail_reader: Default::default(),
            queued_detail: None,
            config,
            backends: Backends {
                http: Arc::new(hsk_sources::FakeHttpGet::new([
                    Ok(br#"{"data":[{"id":"mock"}]}"#.to_vec()),
                    Ok(br#"{"data":[]}"#.to_vec()),
                ])),
                ..Default::default()
            },
            tx,
            refreshers: Refreshers(vec![]),
        };
        effects.apply(vec![Effect::Plan {
            id: 1,
            approved: true,
            dag: false,
            route: hsk_sources::routes::Route {
                output_modalities: None,
                id: "mock".into(),
                base_url: mock.base_url().into(),
                api_key_env: None,
                group: "alias".into(),
                context_length: None,
                cost: hsk_sources::routes::Cost::Unknown,
            },
            fallbacks: vec![],
            intent: "fixture".into(),
            context: hsk_plan::PlanContext {
                snippets: vec![],
                skills: vec![],
                workdir: temp.path().into(),
            },
        }]);
        tokio::time::timeout(Duration::from_secs(2), async {
            while mock.stats().active_requests == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        effects.apply(vec![Effect::CancelModel]);
        tokio::time::timeout(Duration::from_secs(2), async {
            while mock.stats().active_requests != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(rx.try_recv().is_err());
    }
}

#[cfg(test)]
mod dispatch_tests {
    use super::*;
    #[tokio::test]
    async fn fresh_paid_cost_reenters_modal_without_sending() {
        let temp = tempfile::tempdir().unwrap();
        let mock = hsk_mock::MockServer::start(Default::default())
            .await
            .unwrap();
        let mut config = Config {
            policy_dir: temp.path().join("policy"),
            enabled_sources: vec![],
            ..Default::default()
        };
        config.sources.router_url = mock.base_url().into();
        config.sources.router_key_env.clear();
        let (tx, mut rx) = unbounded_channel();
        let mut effects = Effects {
            model: None,
            detail: None,
            detail_reader: Default::default(),
            queued_detail: None,
            config,
            backends: Backends {
                http: Arc::new(hsk_sources::FakeHttpGet::new([
                    Ok(br#"{"data":[{"id":"mock","pricing":{"input":1}}]}"#.to_vec()),
                    Ok(br#"{"data":[]}"#.to_vec()),
                ])),
                ..Default::default()
            },
            tx,
            refreshers: Refreshers(vec![]),
        };
        effects.apply(vec![Effect::Plan {
            id: 1,
            dag: true,
            route: hsk_sources::routes::Route {
                output_modalities: None,
                id: "mock".into(),
                group: "alias".into(),
                base_url: mock.base_url().into(),
                api_key_env: None,
                context_length: None,
                cost: hsk_sources::routes::Cost::Free,
            },
            fallbacks: vec![],
            intent: "test".into(),
            context: hsk_plan::PlanContext {
                snippets: vec![],
                skills: vec![],
                workdir: temp.path().into(),
            },
            approved: false,
        }]);
        let msg = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(msg, Msg::RequestApproval(_)));
        assert_eq!(mock.stats().requests_total, 0);
    }
    fn chain_route(
        id: &str,
        url: &str,
        cost: hsk_sources::routes::Cost,
    ) -> hsk_sources::routes::Route {
        hsk_sources::routes::Route {
            output_modalities: None,
            id: id.into(),
            group: "alias".into(),
            base_url: url.into(),
            api_key_env: None,
            context_length: None,
            cost,
        }
    }
    /// Run one planning effect for a `mock` primary with a `backup` fallback against `catalog`.
    async fn plan_chain(catalog: &'static [u8], approved: bool) -> (Msg, u64) {
        use hsk_sources::routes::Cost;
        let temp = tempfile::tempdir().unwrap();
        let mock = hsk_mock::MockServer::start(Default::default())
            .await
            .unwrap();
        let mut config = Config {
            policy_dir: temp.path().join("policy"),
            enabled_sources: vec![],
            ..Default::default()
        };
        config.sources.router_url = mock.base_url().into();
        config.sources.router_key_env.clear();
        let (tx, mut rx) = unbounded_channel();
        let mut effects = Effects {
            model: None,
            detail: None,
            detail_reader: Default::default(),
            queued_detail: None,
            config,
            backends: Backends {
                http: Arc::new(hsk_sources::FakeHttpGet::new([
                    Ok(catalog.to_vec()),
                    Ok(br#"{"data":[]}"#.to_vec()),
                ])),
                ..Default::default()
            },
            tx,
            refreshers: Refreshers(vec![]),
        };
        effects.apply(vec![Effect::Plan {
            id: 1,
            dag: true,
            route: chain_route("mock", mock.base_url(), Cost::Free),
            fallbacks: vec![chain_route("backup", mock.base_url(), Cost::Free)],
            intent: "test".into(),
            context: hsk_plan::PlanContext {
                snippets: vec![],
                skills: vec![],
                workdir: temp.path().into(),
            },
            approved,
        }]);
        let msg = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        (msg, mock.stats().requests_total)
    }
    #[tokio::test]
    async fn fallback_absent_from_the_fresh_catalog_is_refused_by_name_without_a_request() {
        let (msg, requests) = plan_chain(br#"{"data":[{"id":"mock"}]}"#, true).await;
        let Msg::Planned(1, Err(error)) = msg else {
            panic!("expected a refusal");
        };
        assert_eq!(error, "route \"backup\" is missing from the live catalog");
        assert_eq!(requests, 0);
    }
    #[tokio::test]
    async fn fallback_that_became_paid_reopens_confirmation_with_its_fresh_cost() {
        // Approval was given while both entries were free, so it does not cover the new price.
        for approved in [false, true] {
            let (msg, requests) = plan_chain(
                br#"{"data":[{"id":"mock","pricing":{"input":0}},{"id":"backup","pricing":{"input":1}}]}"#,
                approved,
            )
            .await;
            let Msg::RequestApproval(effect) = msg else {
                panic!("expected a new confirmation");
            };
            let Effect::Plan {
                fallbacks,
                approved: false,
                ..
            } = *effect
            else {
                panic!("expected an unapproved planning effect");
            };
            assert_eq!(fallbacks[0].cost, hsk_sources::routes::Cost::Paid);
            assert_eq!(requests, 0);
        }
    }
    #[test]
    fn detail_tail_keeps_its_offset_and_switching_discards_old_tail() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("tasks/a/events.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "{\"type\":\"tool_result\",\"tool\":\"read_file\",\"ts\":1}\n",
        )
        .unwrap();
        let mut reader = DetailReader::default();
        let mut item = hsk_sources::FleetItem {
            key: format!("runs:{}:task:a", temp.path().display()),
            source: hsk_sources::SourceKind::HskTask,
            title: "a".into(),
            state: hsk_sources::ItemState::Running,
            detail: String::new(),
            updated_ms: 0,
            attention: None,
            open_hint: None,
            model_evidence: None,
            parent: None,
            origin: Default::default(),
        };
        reader.read(&item, 1, &Default::default());
        let offset = reader.tail.offset(&path);
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file, "{{\"type\":\"done\",\"ts\":2}}").unwrap();
        let detail = reader.read(&item, 2, &Default::default());
        assert!(reader.tail.offset(&path) > offset);
        assert_eq!(detail.event_times, [1, 2]);
        item.key = format!("runs:{}:task:b", temp.path().display());
        reader.read(&item, 3, &Default::default());
        assert_eq!(reader.tail.offset(&path), 0);
    }
    #[tokio::test]
    async fn selection_during_inflight_detail_is_queued_and_loaded_after() {
        let item = |key: &str| hsk_sources::FleetItem {
            key: key.into(),
            source: hsk_sources::SourceKind::Tmux,
            title: key.into(),
            state: hsk_sources::ItemState::Running,
            detail: String::new(),
            updated_ms: 0,
            attention: None,
            model_evidence: None,
            parent: None,
            open_hint: None,
            origin: Default::default(),
        };
        let (tx, mut rx) = unbounded_channel();
        let mut effects = Effects {
            model: None,
            detail: None,
            detail_reader: Default::default(),
            queued_detail: None,
            config: Config {
                enabled_sources: vec![],
                ..Default::default()
            },
            backends: Backends::default(),
            tx,
            refreshers: Refreshers(vec![]),
        };
        // Holding the reader keeps the first job's blocking read in flight.
        let reader = effects.detail_reader.clone();
        let held = reader.lock().unwrap();
        effects.apply(vec![Effect::Details(item("tmux:a"))]);
        effects.apply(vec![Effect::Details(item("tmux:b"))]);
        effects.apply(vec![Effect::Details(item("tmux:c"))]);
        assert_eq!(
            effects.queued_detail.as_ref().map(|i| i.key.as_str()),
            Some("tmux:c")
        );
        drop(held);
        let mut seen = vec![];
        tokio::time::timeout(Duration::from_secs(5), async {
            while seen.len() < 2 {
                // Stands in for the 50 ms frame tick, which calls apply with no new effects.
                effects.apply(vec![]);
                if let Ok(Msg::Details(key, _)) = rx.try_recv() {
                    seen.push(key);
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        // The superseded request is never read; the newest selection is.
        assert_eq!(seen, ["tmux:a", "tmux:c"]);
        assert!(effects.queued_detail.is_none());
    }
}
