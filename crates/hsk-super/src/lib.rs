//! Bounded task supervision, durable receipts, and Linux process adapters.

mod acceptance;
mod effects;
mod process;
mod run;

pub use async_trait::async_trait;
pub use effects::{
    ATTEMPTS_FILE, AttemptAction, AttemptRecord, ModelAttribution, RETRY_BLOCKED_SIDE_EFFECTS,
    SideEffects, TOOL_USES_FILE, attribute, model_family,
};
pub use process::{HermesWorker, OpenCodeWorker, SubprocessWorker};
pub use run::{
    DEPENDENCY_GUIDANCE, RunConfig, RunSummary, SuperError, dependency_checks, dependency_excerpt,
    run_all, summarize, summarize_tasks,
};

use hsk_types::{
    ErrorInfo, Status, TaskResult, TaskSpec, Usage, WorkerInfo, WorkerKind, now_rfc3339,
};
use std::path::PathBuf;
use std::time::Instant;
use tokio_util::sync::CancellationToken;

/// An object-safe worker that must finish cleanup when its cancellation token fires.
#[async_trait]
pub trait Worker: Send + Sync {
    /// Execute one attempt, writing worker events at the supplied path.
    async fn run(&self, spec: TaskSpec, events: PathBuf, cancel: CancellationToken) -> TaskResult;
    /// Describe the worker implementation (use the supervisor PID before a child exists).
    fn info(&self) -> WorkerInfo;
    /// True when every side effect of an attempt stays inside `spec.workdir` (the jailed leaf).
    /// Retries of unconfined workers that showed side effects are blocked instead of repeated.
    fn confines_side_effects(&self) -> bool {
        self.info().kind == WorkerKind::Leaf
    }
}

fn outcome(spec: &TaskSpec, status: Status, kind: &str, message: String) -> TaskResult {
    let now = now_rfc3339();
    TaskResult {
        acceptance_note: None,
        accepted: None,
        acceptance_usage: Default::default(),
        task_id: spec.id.clone(),
        status,
        final_text: None,
        turns: 0,
        usage: Usage {
            prompt_tokens: 0,
            completion_tokens: 0,
            total_tokens: 0,
        },
        started_at: now.clone(),
        ended_at: now,
        wall_ms: 0,
        error: Some(ErrorInfo {
            retry_after_ms: None,
            kind: kind.into(),
            message,
            retryable: false,
        }),
        served_models: vec![],
        files_written: Vec::new(),
    }
}

fn elapsed_ms(start: Instant) -> u64 {
    start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}
