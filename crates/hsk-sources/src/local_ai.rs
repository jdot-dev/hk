//! Local inference monitoring: llama-swap `/running` models and `nvidia-smi` GPU health.
//!
//! Both probes are independent and injected. When one is unavailable its half of the snapshot is
//! empty (never stale) and the sanitized failure is recorded; the other half is still reported.
use crate::{CommandRunner, FleetItem, HttpGet, ItemState, SourceError, SourceKind, util};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

/// Fleet origin used for local-inference rows.
pub const LOCAL_AI_SOURCE: SourceKind = SourceKind::LocalAi;
/// Deadline for the llama-swap `/running` request.
pub const HTTP_TIMEOUT: Duration = Duration::from_secs(2);
/// Deadline for the `nvidia-smi` query.
pub const GPU_TIMEOUT: Duration = Duration::from_secs(5);
/// Exact `nvidia-smi` argument vector; field order matches [`parse_gpus`].
pub const NVIDIA_SMI_ARGS: [&str; 2] = [
    "--query-gpu=index,name,memory.used,memory.total,utilization.gpu,temperature.gpu",
    "--format=csv,noheader,nounits",
];

/// One model process reported by llama-swap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalModelInfo {
    /// Model identifier as configured in llama-swap.
    pub name: String,
    /// Raw llama-swap process state (`ready`, `starting`, `stopping`, ...).
    pub state: String,
    /// Upstream proxy URL, when reported.
    pub proxy: Option<String>,
    /// Port parsed from the proxy URL, when present.
    pub proxy_port: Option<u16>,
}

/// One GPU row from `nvidia-smi`; unsupported or `[N/A]` fields are `None`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuInfo {
    /// GPU index.
    pub index: u32,
    /// Product name.
    pub name: String,
    /// Used framebuffer memory in MiB.
    pub memory_used_mib: Option<u64>,
    /// Total framebuffer memory in MiB.
    pub memory_total_mib: Option<u64>,
    /// GPU utilization percentage.
    pub utilization_pct: Option<u32>,
    /// Core temperature in degrees Celsius.
    pub temperature_c: Option<u32>,
}

/// Combined local-inference view for one refresh.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalAiSnapshot {
    /// Models currently known to llama-swap.
    pub running_models: Vec<LocalModelInfo>,
    /// GPU health rows.
    pub gpus: Vec<GpuInfo>,
    /// Fleet rows, one per running model, keyed `local_ai:{model}`.
    pub items: Vec<FleetItem>,
    /// Malformed model entries or GPU lines skipped by this refresh.
    pub skipped: u32,
    /// Sanitized llama-swap failure, if the probe was unavailable.
    pub models_error: Option<String>,
    /// Sanitized `nvidia-smi` failure, if the probe was unavailable.
    pub gpu_error: Option<String>,
    /// Caller-provided epoch milliseconds of this refresh.
    pub fetched_ms: u64,
}

/// Reader for a single llama-swap base URL plus local GPUs; caches the last snapshot.
#[derive(Debug, Clone, Default)]
pub struct LocalAiReader {
    base_url: String,
    snapshot: LocalAiSnapshot,
}

impl LocalAiReader {
    /// Reader for a llama-swap base URL such as `http://127.0.0.1:9292`.
    pub fn new(base_url: impl Into<String>) -> Self {
        let base_url = base_url.into().trim_end_matches('/').to_owned();
        Self {
            base_url,
            snapshot: LocalAiSnapshot::default(),
        }
    }
    /// URL queried for running models.
    pub fn running_url(&self) -> String {
        format!("{}/running", self.base_url)
    }
    /// Cached snapshot without I/O.
    pub fn snapshot(&self) -> &LocalAiSnapshot {
        &self.snapshot
    }
    /// Cached fleet rows without I/O.
    pub fn items(&self) -> &[FleetItem] {
        &self.snapshot.items
    }
    /// Query llama-swap and `nvidia-smi`, replacing the cached snapshot.
    pub fn refresh(
        &mut self,
        http: &dyn HttpGet,
        runner: &dyn CommandRunner,
        now: u64,
    ) -> LocalAiSnapshot {
        let mut snap = LocalAiSnapshot {
            fetched_ms: now,
            ..LocalAiSnapshot::default()
        };
        match http
            .get(&self.running_url(), None, HTTP_TIMEOUT)
            .and_then(|body| parse_running(&body))
        {
            Ok((models, skipped)) => {
                snap.running_models = models;
                snap.skipped = snap.skipped.saturating_add(skipped);
            }
            Err(e) => snap.models_error = Some(e.to_string()),
        }
        match query_gpus(runner) {
            Ok((gpus, skipped)) => {
                snap.gpus = gpus;
                snap.skipped = snap.skipped.saturating_add(skipped);
            }
            Err(e) => snap.gpu_error = Some(e.to_string()),
        }
        snap.items = fleet_items(&snap.running_models, &snap.gpus, now);
        self.snapshot = snap;
        self.snapshot.clone()
    }
}

fn query_gpus(runner: &dyn CommandRunner) -> Result<(Vec<GpuInfo>, u32), SourceError> {
    let output = runner.run("nvidia-smi", &NVIDIA_SMI_ARGS, GPU_TIMEOUT)?;
    if output.status != 0 {
        return Err(SourceError::CommandFailed(output.status));
    }
    let text =
        std::str::from_utf8(&output.stdout).map_err(|_| SourceError::Decode("nvidia-smi"))?;
    Ok(parse_gpus(text))
}

/// Parse a llama-swap `/running` body: `{"running":[...]}` or a bare array.
///
/// Returns the models plus the number of entries skipped for lacking a model name.
pub fn parse_running(body: &[u8]) -> Result<(Vec<LocalModelInfo>, u32), SourceError> {
    let value: Value =
        serde_json::from_slice(body).map_err(|_| SourceError::Decode("llama-swap running"))?;
    let entries = match &value {
        Value::Array(a) => a,
        Value::Object(o) => match o.get("running") {
            Some(Value::Array(a)) => a,
            Some(Value::Null) | None => return Ok((Vec::new(), 0)),
            Some(_) => return Err(SourceError::Decode("llama-swap running")),
        },
        _ => return Err(SourceError::Decode("llama-swap running")),
    };
    let mut models = Vec::with_capacity(entries.len());
    let mut skipped = 0u32;
    for entry in entries {
        let name = entry
            .get("model")
            .or_else(|| entry.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(name) = name else {
            skipped = skipped.saturating_add(1);
            continue;
        };
        let state = entry
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_ascii_lowercase();
        let proxy = entry
            .get("proxy")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let proxy_port = proxy.as_deref().and_then(port_of);
        models.push(LocalModelInfo {
            name: name.to_owned(),
            state,
            proxy,
            proxy_port,
        });
    }
    Ok((models, skipped))
}

/// Port of an `http://host:port[/path]` URL, if explicit.
fn port_of(url: &str) -> Option<u16> {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next()?;
    let (_, port) = authority.rsplit_once(':')?;
    port.parse().ok()
}

/// Parse `nvidia-smi` CSV (noheader, nounits) lines; returns GPUs and malformed-line count.
///
/// The name is the middle field and may itself contain commas, so fields are taken from both ends.
pub fn parse_gpus(text: &str) -> (Vec<GpuInfo>, u32) {
    let mut gpus = Vec::new();
    let mut skipped = 0u32;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        match parse_gpu_line(line) {
            Some(gpu) => gpus.push(gpu),
            None => skipped = skipped.saturating_add(1),
        }
    }
    (gpus, skipped)
}

fn parse_gpu_line(line: &str) -> Option<GpuInfo> {
    let fields: Vec<&str> = line.split(',').map(str::trim).collect();
    if fields.len() < 6 {
        return None;
    }
    let tail = &fields[fields.len() - 4..];
    let index = fields[0].parse().ok()?;
    let name = fields[1..fields.len() - 4].join(",").trim().to_owned();
    if name.is_empty() {
        return None;
    }
    Some(GpuInfo {
        index,
        name,
        memory_used_mib: number(tail[0]),
        memory_total_mib: number(tail[1]),
        utilization_pct: number(tail[2]),
        temperature_c: number(tail[3]),
    })
}

/// Numeric field; `[N/A]`, `[Not Supported]` and other non-numbers are absent.
fn number<T: std::str::FromStr>(field: &str) -> Option<T> {
    field.parse().ok()
}

/// Map a llama-swap process state to a fleet state.
pub fn model_state(state: &str) -> ItemState {
    match state {
        "ready" => ItemState::Running,
        "starting" => ItemState::Waiting,
        "stopping" | "stopped" | "shutdown" => ItemState::Idle,
        "failed" | "error" => ItemState::Failed,
        _ => ItemState::Unknown,
    }
}

/// Fleet rows: one per llama-swap model (`local_ai:{model}`) and one per GPU (`local_ai_gpu:{index}`).
///
/// The two are separate evidence. llama-swap does not report device placement, so model rows
/// never carry GPU numbers and GPU rows never name a model.
pub fn fleet_items(models: &[LocalModelInfo], gpus: &[GpuInfo], now: u64) -> Vec<FleetItem> {
    let mut items: Vec<FleetItem> = models
        .iter()
        .map(|m| {
            let state = model_state(&m.state);
            let mut parts = vec![format!("state {}", m.state)];
            if let Some(port) = m.proxy_port {
                parts.push(format!("port {port}"));
            }
            parts.push("gpu placement not reported".into());
            FleetItem {
                key: format!("local_ai:{}", m.name),
                source: LOCAL_AI_SOURCE,
                title: m.name.clone(),
                state,
                detail: parts.join(" · "),
                updated_ms: now,
                attention: (state == ItemState::Failed)
                    .then(|| format!("local model {} failed", m.name)),
                open_hint: None,
                model_evidence: None,
                parent: None,
                origin: Default::default(),
            }
        })
        .collect();
    items.extend(gpus.iter().map(|g| gpu_item(g, now)));
    items
}

/// One physical GPU as a row; utilization drives Running/Idle, missing data is Unknown.
fn gpu_item(g: &GpuInfo, now: u64) -> FleetItem {
    let mut parts = Vec::new();
    match (g.memory_used_mib, g.memory_total_mib) {
        (Some(u), Some(t)) => parts.push(format!("vram {u}/{t} MiB")),
        _ => parts.push("vram unknown".into()),
    }
    match g.utilization_pct {
        Some(u) => parts.push(format!("util {u}%")),
        None => parts.push("util unknown".into()),
    }
    if let Some(c) = g.temperature_c {
        parts.push(format!("{c}C"));
    }
    let state = match g.utilization_pct {
        Some(0) => ItemState::Idle,
        Some(_) => ItemState::Running,
        None => ItemState::Unknown,
    };
    FleetItem {
        model_evidence: None,
        origin: Default::default(),
        key: format!("local_ai_gpu:{}", g.index),
        source: LOCAL_AI_SOURCE,
        title: util::line(&format!("GPU {} {}", g.index, g.name)),
        state,
        detail: parts.join(" · "),
        updated_ms: now,
        attention: None,
        open_hint: None,
        parent: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CommandOutput, FakeCommandRunner, FakeHttpGet};

    const RUNNING: &str = r#"{"running":[
        {"model":"qwen3-coder","state":"ready","proxy":"http://127.0.0.1:5800","cmd":"llama-server","ttl":0},
        {"model":"gemma-embed","state":"starting","proxy":"http://127.0.0.1:5801/"},
        {"state":"ready"}
    ]}"#;
    const SMI: &str = "0, NVIDIA GeForce RTX 5070, 9000, 12227, 45, 61\n\
                       1, NVIDIA GeForce RTX 5070, 3000, 12227, [N/A], 48\n\
                       garbage line\n";

    fn ok(stdout: &str) -> Result<CommandOutput, SourceError> {
        Ok(CommandOutput {
            status: 0,
            stdout: stdout.as_bytes().to_vec(),
            stderr: vec![],
        })
    }

    #[test]
    fn full_snapshot_from_fakes() {
        let http = FakeHttpGet::new([Ok(RUNNING.as_bytes().to_vec())]);
        let runner = FakeCommandRunner::new([ok(SMI)]);
        let mut reader = LocalAiReader::new("http://127.0.0.1:9292/");
        let snap = reader.refresh(&http, &runner, 42);

        let calls = http.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].url, "http://127.0.0.1:9292/running");
        assert_eq!(calls[0].bearer_env, None);
        let cmds = runner.calls();
        assert_eq!(cmds[0].program, "nvidia-smi");
        assert_eq!(cmds[0].args, NVIDIA_SMI_ARGS.map(String::from).to_vec());

        assert_eq!(snap.running_models.len(), 2);
        assert_eq!(snap.running_models[0].proxy_port, Some(5800));
        assert_eq!(snap.running_models[1].proxy_port, Some(5801));
        assert_eq!(snap.gpus.len(), 2);
        assert_eq!(snap.gpus[1].utilization_pct, None);
        assert_eq!(snap.gpus[1].temperature_c, Some(48));
        assert_eq!(
            snap.skipped, 2,
            "one nameless model and one garbage GPU line"
        );
        assert_eq!(snap.models_error, None);
        assert_eq!(snap.gpu_error, None);
        assert_eq!(snap.fetched_ms, 42);

        let item = &snap.items[0];
        assert_eq!(item.key, "local_ai:qwen3-coder");
        assert_eq!(item.source, LOCAL_AI_SOURCE);
        assert_eq!(item.state, ItemState::Running);
        assert_eq!(item.updated_ms, 42);
        assert_eq!(
            item.detail,
            "state ready · port 5800 · gpu placement not reported"
        );
        assert!(!item.detail.contains("llama-server"), "raw cmd never shown");
        assert_eq!(snap.items[1].state, ItemState::Waiting);
        assert_eq!(snap.items.len(), 4, "two models plus two GPU rows");
        let gpu0 = &snap.items[2];
        assert_eq!(gpu0.key, "local_ai_gpu:0");
        assert_eq!(gpu0.title, "GPU 0 NVIDIA GeForce RTX 5070");
        assert_eq!(gpu0.state, ItemState::Running);
        assert_eq!(gpu0.detail, "vram 9000/12227 MiB · util 45% · 61C");
        assert!(!gpu0.detail.contains("qwen"), "GPU rows never name a model");
        assert_eq!(snap.items[3].state, ItemState::Unknown);
        assert_eq!(
            snap.items[3].detail,
            "vram 3000/12227 MiB · util unknown · 48C"
        );
        assert_eq!(reader.items(), snap.items.as_slice());
    }

    #[test]
    fn both_probes_unavailable_yield_empty_snapshot() {
        let http = FakeHttpGet::new([Err(SourceError::Http)]);
        let runner = FakeCommandRunner::new([Err(SourceError::Io(std::io::Error::from(
            std::io::ErrorKind::NotFound,
        )))]);
        let snap = LocalAiReader::new("http://127.0.0.1:9292").refresh(&http, &runner, 7);
        assert!(snap.running_models.is_empty());
        assert!(snap.gpus.is_empty());
        assert!(snap.items.is_empty());
        assert_eq!(snap.models_error.as_deref(), Some("HTTP request failed"));
        assert!(snap.gpu_error.is_some());
        assert_eq!(snap.fetched_ms, 7);
    }

    #[test]
    fn llama_swap_down_keeps_gpus_and_gpu_down_keeps_models() {
        let mut reader = LocalAiReader::new("http://127.0.0.1:9292");
        let http = FakeHttpGet::new([Err(SourceError::HttpStatus(502))]);
        let runner = FakeCommandRunner::new([ok(SMI)]);
        let snap = reader.refresh(&http, &runner, 1);
        assert!(snap.running_models.is_empty());
        assert_eq!(snap.gpus.len(), 2);
        assert!(
            snap.items
                .iter()
                .all(|i| i.key.starts_with("local_ai_gpu:"))
        );
        assert_eq!(snap.models_error.as_deref(), Some("HTTP status 502"));

        // nvidia-smi present but failing (e.g. driver mismatch) clears GPUs, not stale data.
        let http = FakeHttpGet::new([Ok(RUNNING.as_bytes().to_vec())]);
        let runner = FakeCommandRunner::new([Ok(CommandOutput {
            status: 9,
            stdout: vec![],
            stderr: b"NVIDIA-SMI has failed".to_vec(),
        })]);
        let snap = reader.refresh(&http, &runner, 2);
        assert!(snap.gpus.is_empty());
        assert_eq!(
            snap.gpu_error.as_deref(),
            Some("command exited with status 9")
        );
        assert_eq!(snap.items.len(), 2);
        assert_eq!(
            snap.items[0].detail,
            "state ready · port 5800 · gpu placement not reported"
        );
    }

    #[test]
    fn running_body_variants() {
        let (m, s) = parse_running(br#"[{"model":"a","state":"READY"}]"#).unwrap();
        assert_eq!(
            (m[0].state.as_str(), m[0].proxy_port, s),
            ("ready", None, 0)
        );
        assert_eq!(parse_running(br#"{"running":null}"#).unwrap().0, vec![]);
        assert_eq!(parse_running(b"{}").unwrap().0, vec![]);
        assert!(matches!(
            parse_running(b"not json"),
            Err(SourceError::Decode(_))
        ));
        assert!(parse_running(br#"{"running":"x"}"#).is_err());
        assert!(parse_running(b"3").is_err());
    }

    #[test]
    fn gpu_lines_tolerate_commas_in_name_and_reject_short_lines() {
        let (g, s) = parse_gpus("2, Tesla, Odd Name, 1, 2, [Not Supported], 70\n3, X, 1, 2\n");
        assert_eq!(s, 1);
        assert_eq!(g[0].index, 2);
        assert_eq!(g[0].name, "Tesla,Odd Name");
        assert_eq!(g[0].utilization_pct, None);
        assert_eq!(parse_gpus("").0, vec![]);
        assert_eq!(parse_gpus("x, Name, 1, 2, 3, 4").1, 1);
    }

    #[test]
    fn states_and_ports() {
        assert_eq!(model_state("stopping"), ItemState::Idle);
        assert_eq!(model_state("failed"), ItemState::Failed);
        assert_eq!(model_state("weird"), ItemState::Unknown);
        assert_eq!(port_of("http://127.0.0.1:5800/v1?x=1"), Some(5800));
        assert_eq!(port_of("127.0.0.1:5802"), Some(5802));
        assert_eq!(port_of("http://localhost/"), None);
        let failed = fleet_items(
            &[LocalModelInfo {
                name: "m".into(),
                state: "failed".into(),
                proxy: None,
                proxy_port: None,
            }],
            &[],
            0,
        );
        assert_eq!(failed[0].attention.as_deref(), Some("local model m failed"));
        assert_eq!(
            failed[0].detail,
            "state failed · gpu placement not reported"
        );
    }
}
