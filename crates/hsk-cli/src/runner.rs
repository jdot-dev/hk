use crate::{Mode, executable, sibling};
use anyhow::{Context, Result, ensure};
use hsk_leaf::JsonlSink;
use hsk_llm::{ChatClient, ClientConfig};
use hsk_super::{HermesWorker, SubprocessWorker, Worker, async_trait};
use hsk_types::{
    ErrorInfo, Status, TaskResult, TaskSpec, Usage, WorkerInfo, WorkerKind, now_rfc3339,
};
use std::{
    collections::HashMap,
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;

pub(crate) fn load_tasks(path: &Path) -> Result<Vec<TaskSpec>> {
    let mut specs = Vec::new();
    if path.is_dir() {
        let mut paths = fs::read_dir(path)?
            .map(|entry| entry.map(|e| e.path()))
            .collect::<std::io::Result<Vec<_>>>()?;
        paths.sort();
        for path in paths {
            if !path.is_file() {
                continue;
            }
            let extension = path.extension().and_then(|ext| ext.to_str());
            if !matches!(extension, Some("json" | "toml")) {
                continue;
            }
            let text =
                fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
            // A plan directory includes its draft. A legacy task named dag.json
            // remains a task; skip only the recognized manifest shape.
            if path.file_name().is_some_and(|n| n == "dag.json")
                && serde_json::from_str::<serde_json::Value>(&text)
                    .ok()
                    .is_some_and(|v| v["nodes"].is_array() && v.get("id").is_none())
            {
                continue;
            }
            let spec = if extension == Some("toml") {
                TaskSpec::from_toml_str(&text)
            } else {
                TaskSpec::from_json_str(&text)
            };
            specs.push(spec.with_context(|| format!("task spec {}", path.display()))?);
        }
    } else {
        for (line, text) in BufReader::new(fs::File::open(path)?).lines().enumerate() {
            let text = text?;
            if text.trim().is_empty() {
                continue;
            }
            specs.push(
                TaskSpec::from_json_str(&text)
                    .with_context(|| format!("{} line {}", path.display(), line + 1))?,
            );
        }
    }
    ensure!(
        !specs.is_empty(),
        "no task specifications found at {}",
        path.display()
    );
    Ok(specs)
}

type RouteKey = (String, String, Option<String>, u64);
fn route_key(spec: &TaskSpec) -> RouteKey {
    let route = &spec.route;
    (
        route.base_url.clone(),
        route.model.clone(),
        route.api_key_env.clone(),
        spec.limits.wall_clock_secs,
    )
}

struct InprocWorker {
    clients: HashMap<RouteKey, Result<ChatClient, String>>,
}

/// Run a single admitted route with the caller's already constrained HTTP client.
pub(crate) fn admitted_leaf(spec: &TaskSpec, client: ChatClient) -> Arc<dyn Worker> {
    Arc::new(InprocWorker {
        clients: HashMap::from([(route_key(spec), Ok(client))]),
    })
}

pub(crate) fn leaf_worker(
    mode: Mode,
    leaf: Option<PathBuf>,
    specs: &[TaskSpec],
    environment: &hsk_sources::Environment,
) -> Result<Arc<dyn Worker>> {
    match mode {
        Mode::Subprocess => {
            let mut worker = SubprocessWorker::new(
                executable(&leaf.map(Ok).unwrap_or_else(|| sibling("hsk-leaf"))?)?,
                [
                    "run",
                    "--exit-on-stdin-eof",
                    "--spec",
                    "{spec}",
                    "--events",
                    "{events}",
                    "--result",
                    "{result}",
                ]
                .map(str::to_owned)
                .to_vec(),
            );
            worker.leaf = true;
            worker.private_env = hsk_tui::dispatch::model_routes(specs, true)
                .into_iter()
                .filter_map(|r| r.api_key_env)
                .collect();
            Ok(Arc::new(worker))
        }
        Mode::Inproc => {
            let mut clients = HashMap::new();
            for spec in specs {
                clients.entry(route_key(spec)).or_insert_with(|| {
                    let key = spec.route.api_key_env.as_ref().map(|name| environment.get(name).map_err(|_| format!("API key environment variable {name:?} is missing or not Unicode"))).transpose()?;
                    ChatClient::new(&spec.route.base_url, key, ClientConfig {
                        timeout: std::time::Duration::from_secs(spec.limits.wall_clock_secs),
                        connect_timeout: std::time::Duration::from_secs(spec.limits.wall_clock_secs.min(10)),
                        ..Default::default()
                    }).map_err(|e| e.to_string())
                });
            }
            Ok(Arc::new(InprocWorker { clients }))
        }
    }
}

fn failure(spec: &TaskSpec, message: String) -> TaskResult {
    TaskResult {
        acceptance_note: None,
        accepted: None,
        acceptance_usage: Default::default(),
        task_id: spec.id.clone(),
        status: Status::Failed,
        final_text: None,
        turns: 0,
        usage: Usage {
            prompt_tokens: 0,
            completion_tokens: 0,
            total_tokens: 0,
        },
        started_at: now_rfc3339(),
        ended_at: now_rfc3339(),
        wall_ms: 0,
        error: Some(ErrorInfo {
            retry_after_ms: None,
            kind: "cli_worker".into(),
            message,
            retryable: false,
        }),
        served_models: vec![],
        files_written: vec![],
    }
}

#[async_trait]
impl Worker for InprocWorker {
    async fn run(&self, spec: TaskSpec, events: PathBuf, cancel: CancellationToken) -> TaskResult {
        let client = match self.clients.get(&route_key(&spec)) {
            Some(Ok(client)) => client,
            Some(Err(message)) => return failure(&spec, message.clone()),
            None => return failure(&spec, "route was not prepared".into()),
        };
        let mut sink = match JsonlSink::new(events) {
            Ok(sink) => sink,
            Err(error) => return failure(&spec, format!("event log: {error}")),
        };
        let mut result = hsk_leaf::run_task(spec, client, &mut sink, cancel).await;
        if let Some(error) = sink.error() {
            result.status = Status::Failed;
            result.error = Some(ErrorInfo {
                retry_after_ms: None,
                kind: "event_log".into(),
                message: error.to_string(),
                retryable: false,
            });
        }
        result
    }
    fn info(&self) -> WorkerInfo {
        WorkerInfo {
            kind: WorkerKind::Leaf,
            version: env!("CARGO_PKG_VERSION").into(),
            pid: std::process::id(),
            host: std::fs::read_to_string("/proc/sys/kernel/hostname")
                .map(|s| s.trim().to_owned())
                .unwrap_or_else(|_| "unknown".into()),
        }
    }
}

struct PerTaskHermes(HermesWorker);

pub(crate) fn hermes_worker(
    bin: PathBuf,
    profile: String,
    provider: Option<String>,
    model: Option<String>,
    base_url: Option<String>,
    specs: &[TaskSpec],
) -> Arc<dyn Worker> {
    let mut worker = HermesWorker::new(bin, profile, 1);
    worker.provider = provider;
    worker.model = model;
    worker.base_url = base_url;
    worker.private_env = hsk_tui::dispatch::model_routes(specs, true)
        .into_iter()
        .filter_map(|r| r.api_key_env)
        .collect();
    Arc::new(PerTaskHermes(worker))
}

#[async_trait]
impl Worker for PerTaskHermes {
    async fn run(&self, spec: TaskSpec, events: PathBuf, cancel: CancellationToken) -> TaskResult {
        let mut worker = self.0.clone();
        worker.max_turns = spec.limits.max_turns;
        if worker.provider.as_deref() == Some("custom") {
            worker.model = Some(spec.route.model.clone());
            worker.base_url = Some(spec.route.base_url.clone());
            worker.api_key_env = spec.route.api_key_env.clone();
        }
        worker.run(spec, events, cancel).await
    }
    fn info(&self) -> WorkerInfo {
        self.0.info()
    }
}

pub(crate) async fn validate_routes(
    specs: &[TaskSpec],
    environment: &hsk_sources::Environment,
) -> Result<()> {
    let http = hsk_sources::RealHttpGet {
        environment: environment.clone(),
    };
    let routes = specs.iter().map(|s| s.route.clone()).collect::<Vec<_>>();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut catalogs = std::collections::BTreeMap::new();
        for route in routes {
            let key = (route.base_url.clone(), route.api_key_env.clone());
            if !catalogs.contains_key(&key) {
                let catalog = hsk_sources::routes::fetch_endpoint(
                    &http,
                    &route.base_url,
                    route.api_key_env.as_deref(),
                    false,
                    15,
                    0,
                )
                .with_context(|| format!("live catalog unavailable for route {:?}", route.model))?;
                catalogs.insert(key.clone(), catalog.items);
            }
            ensure!(
                catalogs[&key].iter().any(|r| r.id == route.model),
                "route {:?} is missing from the live catalog",
                route.model
            );
        }
        Ok(())
    })
    .await?
}
