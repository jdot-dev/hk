//! Attribute successful model responses to this run, even across supervisor retries.
use crate::brief::{child, read_file, safe_id};
use anyhow::{Context, Result, ensure};
use hsk_types::{LedgerEntry, TaskSpec, Usage, WorkerEvent};
use nix::fcntl::OFlag;
use serde::Serialize;
use std::{collections::BTreeSet, fs::File, os::unix::fs::OpenOptionsExt, path::Path};

/// Totals from one run, including responses before retries and failures.
#[derive(Default, Serialize)]
pub(super) struct RunUsage {
    scope: &'static str,
    model: String,
    engine: Option<String>,
    commit: Option<String>,
    served_models: BTreeSet<String>,
    concurrency: u32,
    wall_ms: u64,
    requests: u64,
    responses: u64,
    estimated_responses: u64,
    #[serde(flatten)]
    tokens: Usage,
    cached_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
    request_ms: u64,
    prompt_ms: Option<f64>,
    decode_ms: Option<f64>,
}

// A subtotal with a missing observation would look like an exact count. Keep it unknown.
fn sum<T>(
    first: bool,
    total: Option<T>,
    value: Option<T>,
    add: impl FnOnce(T, T) -> T,
) -> Option<T> {
    if first {
        value
    } else {
        Some(add(total?, value?))
    }
}

impl RunUsage {
    fn record(&mut self, id: &str, event: WorkerEvent) -> Result<()> {
        if let WorkerEvent::ModelRequest { task_id, .. } = &event {
            ensure!(task_id == id, "model request belongs to a different task");
            self.requests += 1;
        }
        let WorkerEvent::ModelResponse {
            task_id,
            served_model,
            usage,
            accounting,
            latency_ms,
            ..
        } = event
        else {
            return Ok(());
        };
        ensure!(task_id == id, "model response belongs to a different task");
        let detail = accounting.context("missing Basalt response accounting")?;
        if let Some(model) = served_model {
            self.served_models.insert(model);
        }
        let first = self.responses == 0;
        self.cached_tokens = sum(
            first,
            self.cached_tokens,
            detail.cached_tokens,
            u64::saturating_add,
        );
        self.reasoning_tokens = sum(
            first,
            self.reasoning_tokens,
            detail.reasoning_tokens,
            u64::saturating_add,
        );
        self.prompt_ms = sum(first, self.prompt_ms, detail.prompt_ms, |x, y| x + y);
        self.decode_ms = sum(first, self.decode_ms, detail.decode_ms, |x, y| x + y);
        self.responses += 1;
        self.estimated_responses += u64::from(detail.estimated);
        self.request_ms = self.request_ms.saturating_add(latency_ms);
        let t = &mut self.tokens;
        t.prompt_tokens = t.prompt_tokens.saturating_add(usage.prompt_tokens);
        t.completion_tokens = t.completion_tokens.saturating_add(usage.completion_tokens);
        t.total_tokens = t.total_tokens.saturating_add(usage.total_tokens);
        Ok(())
    }

    /// Print a run summary, marking absent observations as unknown.
    pub(super) fn print(&self, json: bool) -> Result<()> {
        if json {
            println!("{}", serde_json::to_string_pretty(self)?);
        } else {
            let value = |v: Option<u64>| v.map_or_else(|| "?".into(), |n| n.to_string());
            println!(
                "HK run {}  commit={}  requests={}  responses={}  estimated={}  prompt={}  cached={}  completion={}  reasoning={}  total={}  request_ms={}  wall_ms={}",
                self.model,
                self.commit.as_deref().unwrap_or("unknown"),
                self.requests,
                self.responses,
                self.estimated_responses,
                self.tokens.prompt_tokens,
                value(self.cached_tokens),
                self.tokens.completion_tokens,
                value(self.reasoning_tokens),
                self.tokens.total_tokens,
                self.request_ms,
                self.wall_ms
            );
        }
        Ok(())
    }
}

/// Read each started task's append-only event stream exactly once.
pub(super) fn from_run(path: &Path) -> Result<RunUsage> {
    let root = File::options()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_DIRECTORY).bits())
        .open(path)
        .context("open Basalt run directory")?;
    let mut budget = 128 * 1024 * 1024;
    let ledger = read_file(&root, "run.jsonl", 16 * 1024 * 1024, &mut budget)?;
    let mut ids = BTreeSet::new();
    let mut report = RunUsage {
        scope: "hk_run",
        ..Default::default()
    };
    let mut wall = None;
    for entry in serde_json::Deserializer::from_slice(&ledger).into_iter::<LedgerEntry>() {
        match entry? {
            LedgerEntry::RunStarted { concurrency, .. } => report.concurrency = concurrency,
            LedgerEntry::TaskStarted { task_id, .. } => {
                ensure!(safe_id(&task_id), "invalid task ID");
                ids.insert(task_id);
            }
            LedgerEntry::RunFinished { wall_ms, .. } => wall = Some(wall_ms),
            _ => {}
        }
    }
    report.wall_ms = wall.context("Basalt run is incomplete")?;
    ensure!(
        report.concurrency > 0 && !ids.is_empty(),
        "no started Basalt tasks"
    );
    let tasks = child(&root, "tasks", true)?;
    for id in ids {
        let dir = child(&tasks, &id, true)?;
        let spec: TaskSpec =
            serde_json::from_slice(&read_file(&dir, "spec.json", 8 * 1024 * 1024, &mut budget)?)?;
        ensure!(
            spec.id == id
                && spec
                    .metadata
                    .get("hk.provider")
                    .is_some_and(|p| p == "basalt")
                && safe_id(&spec.route.model),
            "task {id} is not a Basalt task"
        );
        let engine = spec.metadata.get("hk.basalt.engine").cloned();
        let commit = spec.metadata.get("hk.basalt.commit").cloned();
        ensure!(
            commit.as_deref().is_none_or(super::endpoint::valid_commit),
            "invalid Basalt commit"
        );
        if report.model.is_empty() {
            report.model = spec.route.model;
            report.engine = engine;
            report.commit = commit;
        } else {
            ensure!(
                spec.route.model == report.model
                    && engine == report.engine
                    && commit == report.commit,
                "mixed Basalt routes"
            );
        }
        let events = read_file(&dir, "events.jsonl", 32 * 1024 * 1024, &mut budget)
            .with_context(|| format!("read events for task {id}"))?;
        for event in serde_json::Deserializer::from_slice(&events).into_iter::<WorkerEvent>() {
            report.record(&id, event?)?;
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hsk_types::ResponseAccounting;

    // Compare incremental accounting to independent, widened arithmetic. Include a missing
    // observation at every position, zero, high cache reuse, estimates and overflow.
    #[test]
    fn response_subsets_are_never_charged_twice() {
        let cases = [
            (0, 0, Some(0), Some(0), false),
            (12, 3, Some(12), Some(3), false),
            (9, 5, None, Some(2), false),
            (5, 1, Some(1), None, false),
            (6, 7, None, None, true),
            (u64::MAX - 1, 1, Some(u64::MAX - 1), Some(1), false),
        ];
        let clamp = |n: u128| n.min(u128::from(u64::MAX)) as u64;
        for len in 0..=5 {
            for mut pattern in 0..cases.len().pow(len) {
                let mut report = RunUsage::default();
                let mut rows = Vec::new();
                for turn in 0..len {
                    let row = cases[pattern % cases.len()];
                    pattern /= cases.len();
                    rows.push(row);
                    let (
                        prompt_tokens,
                        completion_tokens,
                        cached_tokens,
                        reasoning_tokens,
                        estimated,
                    ) = row;
                    report
                        .record(
                            "a",
                            WorkerEvent::ModelResponse {
                                ts: String::new(),
                                task_id: "a".into(),
                                turn,
                                served_model: None,
                                finish_reason: "stop".into(),
                                latency_ms: 1,
                                usage: Usage {
                                    prompt_tokens,
                                    completion_tokens,
                                    total_tokens: prompt_tokens + completion_tokens,
                                },
                                accounting: Some(ResponseAccounting {
                                    estimated,
                                    cached_tokens,
                                    reasoning_tokens,
                                    prompt_ms: None,
                                    decode_ms: None,
                                }),
                            },
                        )
                        .unwrap();
                }
                let prompt = rows.iter().map(|r| u128::from(r.0)).sum::<u128>();
                let completion = rows.iter().map(|r| u128::from(r.1)).sum::<u128>();
                assert_eq!(report.tokens.prompt_tokens, clamp(prompt));
                assert_eq!(report.tokens.completion_tokens, clamp(completion));
                assert_eq!(report.tokens.total_tokens, clamp(prompt + completion));
                assert_eq!(
                    report.estimated_responses,
                    rows.iter().filter(|r| r.4).count() as u64
                );
                let subset = |values: Vec<Option<u64>>| {
                    if values.is_empty() {
                        None
                    } else {
                        values
                            .into_iter()
                            .map(|n| n.map(u128::from))
                            .sum::<Option<u128>>()
                            .map(clamp)
                    }
                };
                assert_eq!(
                    report.cached_tokens,
                    subset(rows.iter().map(|r| r.2).collect())
                );
                assert_eq!(
                    report.reasoning_tokens,
                    subset(rows.iter().map(|r| r.3).collect())
                );
            }
        }
    }
}
