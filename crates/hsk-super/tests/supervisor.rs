use hsk_super::{RunConfig, Worker, async_trait, run_all, summarize};
use hsk_types::*;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

fn spec(root: &Path, id: &str) -> TaskSpec {
    TaskSpec {
        accept: vec![],
        id: id.into(),
        prompt: "a synthetic task".into(),
        workdir: root.into(),
        policy: Policy {
            name: "test".into(),
            system_prompt: "test".into(),
            tool_descriptions: BTreeMap::new(),
            temperature: None,
            max_output_tokens: None,
        },
        route: ModelRoute {
            base_url: "http://unused.invalid".into(),
            model: "fake".into(),
            api_key_env: None,
        },
        limits: Limits::default(),
        tools: vec![],
        result_file: None,
        metadata: BTreeMap::new(),
        depends_on: vec![],
        context_from_deps: true,
    }
}

fn result(spec: &TaskSpec, status: Status) -> TaskResult {
    TaskResult {
        acceptance_note: None,
        accepted: None,
        acceptance_usage: Default::default(),
        task_id: spec.id.clone(),
        status,
        final_text: Some("ok".into()),
        turns: 1,
        usage: Usage {
            prompt_tokens: 1,
            completion_tokens: 2,
            total_tokens: 3,
        },
        started_at: now_rfc3339(),
        ended_at: now_rfc3339(),
        wall_ms: 0,
        error: None,
        served_models: vec![],
        files_written: vec![],
    }
}

struct Fake {
    active: AtomicUsize,
    peak: AtomicUsize,
    calls: Mutex<HashMap<String, usize>>,
    delay: Duration,
    started: tokio::sync::Notify,
    barrier: Option<tokio::sync::Barrier>,
}
impl Fake {
    fn new(delay: Duration) -> Self {
        Self {
            active: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            calls: Mutex::new(HashMap::new()),
            delay,
            started: tokio::sync::Notify::new(),
            barrier: None,
        }
    }
}
struct Active<'a>(&'a AtomicUsize);
impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
#[async_trait]
impl Worker for Fake {
    async fn run(&self, spec: TaskSpec, events: PathBuf, cancel: CancellationToken) -> TaskResult {
        let count = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        let _active = Active(&self.active);
        self.peak.fetch_max(count, Ordering::SeqCst);
        let attempt = {
            let mut calls = self.calls.lock().unwrap();
            let count = calls.entry(spec.id.clone()).or_default();
            *count += 1;
            *count
        };
        self.started.notify_one();
        fs::write(events, "").unwrap();
        if spec.id == "panic" {
            panic!("synthetic worker panic");
        }
        if let Some(barrier) = &self.barrier {
            barrier.wait().await;
        }
        if !self.delay.is_zero() {
            tokio::select! {
                () = tokio::time::sleep(self.delay) => {},
                () = cancel.cancelled() => return result(&spec, Status::Cancelled),
            }
        }
        let status = match spec.id.as_str() {
            "retry" | "permanent" => Status::Failed,
            "recover" if attempt < 2 => Status::Failed,
            "budget" => Status::BudgetExceeded,
            "turns" => Status::MaxTurns,
            "timeout" => Status::TimedOut,
            _ => Status::Done,
        };
        let mut result = result(&spec, status);
        if result.status == Status::Failed {
            result.error = Some(ErrorInfo {
                retry_after_ms: None,
                kind: "fake".into(),
                message: "synthetic failure".into(),
                retryable: spec.id != "permanent",
            });
        }
        result
    }
    fn info(&self) -> WorkerInfo {
        WorkerInfo {
            kind: WorkerKind::External,
            version: "test".into(),
            pid: std::process::id(),
            host: "test".into(),
        }
    }
}
fn config(root: &Path, concurrency: usize) -> RunConfig {
    RunConfig {
        run_id: "test-run".into(),
        out_dir: root.join("run"),
        concurrency,
        max_attempts: 3,
        run_deadline_secs: None,
    }
}
fn read_result(root: &Path, id: &str) -> TaskResult {
    serde_json::from_slice(&fs::read(root.join("run/tasks").join(id).join("result.json")).unwrap())
        .unwrap()
}
fn ledger(root: &Path) -> Vec<LedgerEntry> {
    fs::read_to_string(root.join("run/run.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}
fn assert_artifacts(root: &Path, specs: &[TaskSpec]) {
    for spec in specs {
        let dir = root.join("run/tasks").join(&spec.id);
        let spec_bytes = fs::read(dir.join("spec.json")).unwrap();
        let result_bytes = fs::read(dir.join("result.json")).unwrap();
        let receipt: Receipt =
            serde_json::from_slice(&fs::read(dir.join("receipt.json")).unwrap()).unwrap();
        assert_eq!(receipt.schema, "hsk.receipt.v1");
        assert_eq!(receipt.spec_sha256, sha256_hex(&spec_bytes));
        assert_eq!(
            receipt.policy_sha256,
            sha256_hex(canonical_json(&spec.policy).as_bytes())
        );
        assert_eq!(receipt.result_sha256, sha256_hex(&result_bytes));
        let result: TaskResult = serde_json::from_slice(&result_bytes).unwrap();
        assert_eq!(receipt.status, result.status);
        assert_eq!(receipt.exit_code, result.status.exit_code());
        assert_eq!(receipt.task_id, spec.id);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrency_ledger_receipts_and_status_counts() {
    let temp = TempDir::new().unwrap();
    let specs: Vec<_> = (0..20)
        .map(|n| spec(temp.path(), &format!("task-{n}")))
        .chain(["permanent", "budget", "turns", "timeout"].map(|id| spec(temp.path(), id)))
        .collect();
    let mut fake = Fake::new(Duration::ZERO);
    fake.barrier = Some(tokio::sync::Barrier::new(4));
    let fake = Arc::new(fake);
    let summary = run_all(
        config(temp.path(), 4),
        specs.clone(),
        fake.clone(),
        CancellationToken::new(),
    )
    .await;
    assert!(summary.errors.is_empty(), "{:?}", summary.errors);
    assert_eq!(fake.peak.load(Ordering::SeqCst), 4);
    assert_eq!(
        (
            summary.tasks,
            summary.completed,
            summary.done,
            summary.failed
        ),
        (24, 24, 20, 1)
    );
    assert_eq!(
        (
            summary.budget_exceeded,
            summary.max_turns,
            summary.timed_out
        ),
        (1, 1, 1)
    );
    assert!(summary.p95_wall_ms >= summary.p50_wall_ms);
    assert_artifacts(temp.path(), &specs);
    let entries = ledger(temp.path());
    assert!(matches!(
        entries.first(),
        Some(LedgerEntry::RunStarted {
            tasks: 24,
            concurrency: 4,
            ..
        })
    ));
    assert!(matches!(
        entries.last(),
        Some(LedgerEntry::RunFinished {
            done: 20,
            failed: 4,
            ..
        })
    ));
    assert_eq!(
        entries
            .iter()
            .filter(|e| matches!(e, LedgerEntry::TaskFinished { .. }))
            .count(),
        24
    );
    assert_eq!(summarize(temp.path().join("run")), summary);
}

#[tokio::test]
async fn retries_preserve_attempts_and_panic_is_isolated() {
    let temp = TempDir::new().unwrap();
    let specs = ["retry", "permanent", "recover", "panic", "ok"]
        .map(|id| spec(temp.path(), id))
        .to_vec();
    let fake = Arc::new(Fake::new(Duration::ZERO));
    let summary = run_all(
        config(temp.path(), 2),
        specs.clone(),
        fake.clone(),
        CancellationToken::new(),
    )
    .await;
    assert!(summary.errors.is_empty(), "{:?}", summary.errors);
    assert_eq!((summary.done, summary.failed), (2, 3));
    let calls = fake.calls.lock().unwrap();
    assert_eq!(calls["retry"], 3);
    assert_eq!(calls["permanent"], 1);
    assert_eq!(calls["recover"], 2);
    for attempt in [1, 2] {
        let path = temp
            .path()
            .join(format!("run/tasks/retry/result.attempt-{attempt}.json"));
        let prior: TaskResult = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(prior.status, Status::Failed);
    }
    assert!(
        !temp
            .path()
            .join("run/tasks/retry/result.attempt-3.json")
            .exists()
    );
    assert!(
        !temp
            .path()
            .join("run/tasks/permanent/result.attempt-1.json")
            .exists()
    );
    assert_eq!(
        read_result(temp.path(), "panic").error.unwrap().kind,
        "panic"
    );
    assert_artifacts(temp.path(), &specs);
}

async fn cancellation(deadline: bool) {
    let temp = TempDir::new().unwrap();
    let specs: Vec<_> = (0..10)
        .map(|n| spec(temp.path(), &format!("task-{n}")))
        .collect();
    let fake = Arc::new(Fake::new(Duration::from_secs(300)));
    let cancel = CancellationToken::new();
    let mut cfg = config(temp.path(), 2);
    if deadline {
        cfg.run_deadline_secs = Some(1);
    }
    let run = tokio::spawn(run_all(cfg, specs.clone(), fake.clone(), cancel.clone()));
    if !deadline {
        // Wait for both initial workers, without a timing-based cancellation race.
        while fake.active.load(Ordering::SeqCst) < 2 {
            fake.started.notified().await;
        }
        cancel.cancel();
    }
    let summary = tokio::time::timeout(Duration::from_secs(3), run)
        .await
        .unwrap()
        .unwrap();
    assert!(summary.errors.is_empty(), "{:?}", summary.errors);
    assert_eq!(summary.cancelled, 10);
    assert_eq!(fake.calls.lock().unwrap().len(), 2);
    assert_eq!(fake.active.load(Ordering::SeqCst), 0);
    assert_artifacts(temp.path(), &specs);
    let never_started: Receipt = serde_json::from_slice(
        &fs::read(temp.path().join("run/tasks/task-9/receipt.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(never_started.attempt, 0);
    assert_eq!(read_result(temp.path(), "task-9").wall_ms, 0);
}
#[tokio::test]
async fn external_cancellation_accounts_for_queued_tasks() {
    cancellation(false).await;
}
#[tokio::test]
async fn deadline_cancels_running_and_never_starts_queued() {
    cancellation(true).await;
}

#[tokio::test]
async fn pre_cancelled_and_zero_deadline_start_nothing() {
    for deadline in [None, Some(0)] {
        let temp = TempDir::new().unwrap();
        let specs = vec![spec(temp.path(), "one")];
        let fake = Arc::new(Fake::new(Duration::ZERO));
        let token = CancellationToken::new();
        if deadline.is_none() {
            token.cancel();
        }
        let mut cfg = config(temp.path(), 1);
        cfg.run_deadline_secs = deadline;
        let summary = run_all(cfg, specs.clone(), fake.clone(), token).await;
        assert_eq!(summary.cancelled, 1);
        assert!(fake.calls.lock().unwrap().is_empty());
        assert_artifacts(temp.path(), &specs);
    }
}

#[tokio::test]
async fn summarize_recovers_partial_ledger_and_uses_final_results_only() {
    let temp = TempDir::new().unwrap();
    let specs = vec![spec(temp.path(), "one"), spec(temp.path(), "two")];
    run_all(
        config(temp.path(), 1),
        specs,
        Arc::new(Fake::new(Duration::ZERO)),
        CancellationToken::new(),
    )
    .await;
    let entries = ledger(temp.path());
    let prefix = format!(
        "{}\n{}\n{{\"type\":\"task_fini",
        canonical_json(&entries[0]),
        canonical_json(&entries[1])
    );
    fs::write(temp.path().join("run/run.jsonl"), prefix).unwrap();
    fs::remove_file(temp.path().join("run/tasks/two/result.json")).unwrap();
    let summary = summarize(temp.path().join("run"));
    assert!(!summary.finished);
    assert_eq!((summary.tasks, summary.completed, summary.done), (2, 1, 1));
    assert!(summary.errors.is_empty(), "{:?}", summary.errors);
    assert!(summary.wall_ms < 10_000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scale_2000_tasks_at_concurrency_256() {
    let temp = TempDir::new().unwrap();
    let specs: Vec<_> = (0..2000)
        .map(|n| spec(temp.path(), &format!("task-{n}")))
        .collect();
    let fake = Arc::new(Fake::new(Duration::ZERO));
    let summary = run_all(
        config(temp.path(), 256),
        specs.clone(),
        fake.clone(),
        CancellationToken::new(),
    )
    .await;
    assert!(summary.errors.is_empty(), "{:?}", summary.errors);
    assert_eq!(summary.done, 2000);
    assert!(fake.peak.load(Ordering::SeqCst) <= 256);
    assert_eq!(
        ledger(temp.path())
            .iter()
            .filter(|e| matches!(e, LedgerEntry::TaskFinished { .. }))
            .count(),
        2000
    );
    assert_artifacts(temp.path(), &specs);
}

#[tokio::test]
async fn invalid_configuration_and_existing_ledger_are_reported() {
    let temp = TempDir::new().unwrap();
    let fake = Arc::new(Fake::new(Duration::ZERO));
    let invalid = run_all(
        config(temp.path(), 0),
        vec![],
        fake.clone(),
        CancellationToken::new(),
    )
    .await;
    assert!(!invalid.errors.is_empty());
    let first = run_all(
        config(temp.path(), 1),
        vec![],
        fake.clone(),
        CancellationToken::new(),
    )
    .await;
    assert!(first.errors.is_empty());
    let original = fs::read(temp.path().join("run/run.jsonl")).unwrap();
    let again = run_all(
        config(temp.path(), 1),
        vec![],
        fake,
        CancellationToken::new(),
    )
    .await;
    assert!(!again.errors.is_empty());
    assert_eq!(
        fs::read(temp.path().join("run/run.jsonl")).unwrap(),
        original
    );
}

struct LateDone;
#[async_trait]
impl Worker for LateDone {
    async fn run(&self, spec: TaskSpec, _: PathBuf, cancel: CancellationToken) -> TaskResult {
        cancel.cancel();
        tokio::task::yield_now().await;
        result(&spec, Status::Done)
    }
    fn info(&self) -> WorkerInfo {
        Fake::new(Duration::ZERO).info()
    }
}
#[tokio::test]
async fn done_after_cancel_stays_done() {
    let temp = TempDir::new().unwrap();
    let summary = run_all(
        config(temp.path(), 1),
        vec![spec(temp.path(), "done")],
        Arc::new(LateDone),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(summary.done, 1);
    assert_eq!(read_result(temp.path(), "done").status, Status::Done);
}

#[tokio::test]
async fn preexisting_tasks_does_not_create_ledger() {
    let temp = TempDir::new().unwrap();
    fs::create_dir_all(temp.path().join("run/tasks")).unwrap();
    let summary = run_all(
        config(temp.path(), 1),
        vec![],
        Arc::new(Fake::new(Duration::ZERO)),
        CancellationToken::new(),
    )
    .await;
    assert!(!summary.errors.is_empty());
    assert!(!temp.path().join("run/run.jsonl").exists());
}

struct BlockPreparation {
    root: PathBuf,
    spec_file: bool,
}
#[async_trait]
impl Worker for BlockPreparation {
    async fn run(&self, _: TaskSpec, _: PathBuf, _: CancellationToken) -> TaskResult {
        panic!("must not launch")
    }
    fn info(&self) -> WorkerInfo {
        let path = self.root.join("run/tasks/blocked");
        if self.spec_file {
            fs::create_dir_all(path.join("spec.json")).unwrap();
        } else {
            fs::write(path, "blocked").unwrap();
        }
        Fake::new(Duration::ZERO).info()
    }
}
#[tokio::test]
async fn preparation_failure_finishes_task() {
    for spec_file in [false, true] {
        let temp = TempDir::new().unwrap();
        let summary = run_all(
            config(temp.path(), 1),
            vec![spec(temp.path(), "blocked")],
            Arc::new(BlockPreparation {
                root: temp.path().into(),
                spec_file,
            }),
            CancellationToken::new(),
        )
        .await;
        assert_eq!((summary.completed, summary.failed), (1, 1));
        assert!(ledger(temp.path()).iter().any(|e| matches!(e, LedgerEntry::TaskFinished { task_id, status: Status::Failed, attempt: 1, .. } if task_id == "blocked")));
    }
}

#[tokio::test]
async fn invalid_spec_is_failed_without_canonical_json_panic() {
    use std::os::unix::ffi::OsStringExt;
    let temp = TempDir::new().unwrap();
    let mut invalid = spec(temp.path(), "invalid");
    invalid.workdir = PathBuf::from(std::ffi::OsString::from_vec(b"/bad-\xff".to_vec()));
    let summary = run_all(
        config(temp.path(), 1),
        vec![invalid],
        Arc::new(Fake::new(Duration::ZERO)),
        CancellationToken::new(),
    )
    .await;
    assert_eq!((summary.completed, summary.failed), (1, 1));
    assert!(summary.finished);
    assert_eq!(read_result(temp.path(), "invalid").status, Status::Failed);
}

struct RetryThenCancel {
    token: CancellationToken,
}
#[async_trait]
impl Worker for RetryThenCancel {
    async fn run(&self, spec: TaskSpec, _: PathBuf, _: CancellationToken) -> TaskResult {
        if spec.id == "stop" {
            self.token.cancel();
            return result(&spec, Status::Done);
        }
        let mut r = result(&spec, Status::Failed);
        r.error = Some(ErrorInfo {
            retry_after_ms: None,
            kind: "retry".into(),
            message: "retry".into(),
            retryable: true,
        });
        r
    }
    fn info(&self) -> WorkerInfo {
        Fake::new(Duration::ZERO).info()
    }
}
#[tokio::test]
async fn retry_then_cancel_uses_next_attempt() {
    let temp = TempDir::new().unwrap();
    let token = CancellationToken::new();
    let summary = run_all(
        config(temp.path(), 1),
        vec![spec(temp.path(), "retry"), spec(temp.path(), "stop")],
        Arc::new(RetryThenCancel {
            token: token.clone(),
        }),
        token,
    )
    .await;
    assert!(summary.finished);
    let entries: Vec<_> = ledger(temp.path())
        .into_iter()
        .filter_map(|e| match e {
            LedgerEntry::TaskFinished {
                task_id,
                attempt,
                status,
                ..
            } if task_id == "retry" => Some((attempt, status)),
            _ => None,
        })
        .collect();
    assert_eq!(entries, vec![(1, Status::Failed), (2, Status::Cancelled)]);
    let receipt: Receipt = serde_json::from_slice(
        &fs::read(temp.path().join("run/tasks/retry/receipt.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(receipt.attempt, 2);
    assert_eq!(receipt.status, read_result(temp.path(), "retry").status);
    let old: TaskResult = serde_json::from_slice(
        &fs::read(temp.path().join("run/tasks/retry/result.attempt-1.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(old.status, Status::Failed);
}

struct BlockResult;
#[async_trait]
impl Worker for BlockResult {
    async fn run(&self, spec: TaskSpec, events: PathBuf, _: CancellationToken) -> TaskResult {
        fs::create_dir(events.with_file_name("result.json")).unwrap();
        result(&spec, Status::Done)
    }
    fn info(&self) -> WorkerInfo {
        Fake::new(Duration::ZERO).info()
    }
}
#[tokio::test]
async fn result_persistence_failure_is_reported_and_ledger_finishes() {
    let temp = TempDir::new().unwrap();
    let summary = run_all(
        config(temp.path(), 1),
        vec![spec(temp.path(), "blocked")],
        Arc::new(BlockResult),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(summary.completed, 1);
    assert!(summary.finished && !summary.errors.is_empty());
    assert!(
        ledger(temp.path())
            .iter()
            .any(|e| matches!(e, LedgerEntry::TaskFinished { .. }))
    );
    assert!(matches!(
        ledger(temp.path()).last(),
        Some(LedgerEntry::RunFinished { .. })
    ));
}
