use hsk_super::{
    DEPENDENCY_GUIDANCE, RunConfig, Worker, async_trait, dependency_excerpt, run_all, summarize,
};
use hsk_types::{
    ErrorInfo, LedgerEntry, Receipt, Status, TaskResult, TaskSpec, Usage, WorkerInfo, WorkerKind,
    now_rfc3339, sha256_hex,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{Barrier, Notify};
use tokio_util::sync::CancellationToken;

fn spec(root: &Path, id: &str, deps: &[&str]) -> TaskSpec {
    serde_json::from_value(json!({"id":id,"prompt":format!("prompt {id}"),"workdir":root,
        "policy":{"name":"test","system_prompt":"test"},"route":{"base_url":"http://unused.invalid","model":"test"},
        "limits":{"max_turns":1,"wall_clock_secs":10},"depends_on":deps})).unwrap()
}
fn config(root: &Path) -> RunConfig {
    RunConfig {
        run_id: "dag".into(),
        out_dir: root.join("run"),
        concurrency: 4,
        max_attempts: 2,
        run_deadline_secs: None,
    }
}
#[derive(Default)]
struct Probe {
    files: Vec<PathBuf>,
    calls: Mutex<Vec<(String, String)>>,
    attempts: Mutex<HashMap<String, u32>>,
    middle: Option<Barrier>,
    hold: bool,
    started: Notify,
    long: bool,
}
#[async_trait]
impl Worker for Probe {
    async fn run(&self, spec: TaskSpec, events: PathBuf, cancel: CancellationToken) -> TaskResult {
        assert_ne!(spec.id, "panic", "synthetic dependency panic");
        let root = events.parent().unwrap().parent().unwrap().parent().unwrap();
        let pid: Value =
            serde_json::from_slice(&fs::read(root.join("supervisor.pid")).unwrap()).unwrap();
        assert_eq!(pid["pid"], std::process::id());
        assert!(pid["started_at"].as_str().is_some());
        self.calls
            .lock()
            .unwrap()
            .push((spec.id.clone(), spec.prompt.clone()));
        let attempt = {
            let mut attempts = self.attempts.lock().unwrap();
            let n = attempts.entry(spec.id.clone()).or_default();
            *n += 1;
            *n
        };
        if matches!(spec.id.as_str(), "B" | "C")
            && let Some(barrier) = &self.middle
        {
            barrier.wait().await;
        }
        self.started.notify_one();
        let mut status = Status::Done;
        if self.hold || spec.id == "blocker" {
            cancel.cancelled().await;
            status = Status::Cancelled;
        }
        let fail =
            spec.id == "fail" || spec.id == "exhaust" || (spec.id == "retry" && attempt == 1);
        if fail {
            status = Status::Failed;
        }
        TaskResult {
            acceptance_note: None,
            accepted: None,
            acceptance_usage: Default::default(),
            task_id: spec.id.clone(),
            status,
            final_text: Some(if self.long {
                format!("{}€tail", "x".repeat(7999))
            } else {
                format!("answer {}", spec.id)
            }),
            turns: 1,
            usage: Usage {
                prompt_tokens: 0,
                completion_tokens: 0,
                total_tokens: 0,
            },
            started_at: now_rfc3339(),
            ended_at: now_rfc3339(),
            wall_ms: 0,
            error: fail.then(|| ErrorInfo {
                retry_after_ms: Some(100),
                kind: "test".into(),
                message: "test".into(),
                retryable: matches!(spec.id.as_str(), "retry" | "exhaust"),
            }),
            served_models: vec![],
            files_written: self.files.clone(),
        }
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
fn result(root: &Path, id: &str) -> TaskResult {
    serde_json::from_slice(&fs::read(root.join(format!("run/tasks/{id}/result.json"))).unwrap())
        .unwrap()
}
fn artifacts(root: &Path, specs: &[TaskSpec]) {
    for spec in specs {
        let dir = root.join("run/tasks").join(&spec.id);
        let receipt: Receipt =
            serde_json::from_slice(&fs::read(dir.join("receipt.json")).unwrap()).unwrap();
        assert_eq!(
            receipt.spec_sha256,
            sha256_hex(&fs::read(dir.join("spec.json")).unwrap())
        );
        assert_eq!(receipt.status, result(root, &spec.id).status);
    }
    let ledger = fs::read_to_string(root.join("run/run.jsonl")).unwrap();
    for (index, line) in ledger.lines().enumerate() {
        let mut entry: Value = serde_json::from_str(line).unwrap();
        assert_eq!(entry["seq"], index + 1);
        entry.as_object_mut().unwrap().remove("seq");
        let old: LedgerEntry = serde_json::from_value(entry).unwrap();
        assert_eq!(serde_json::to_value(old).unwrap()["seq"], 0);
    }
    assert!(ledger.lines().last().unwrap().contains("run_finished"));
    assert!(!root.join("run/supervisor.pid").exists());
}
#[tokio::test]
async fn chain_context_sequence_original_receipts_and_pid() {
    let temp = tempfile::tempdir().unwrap();
    let specs = vec![
        spec(temp.path(), "C", &["A", "B"]),
        spec(temp.path(), "B", &["A"]),
        spec(temp.path(), "A", &[]),
    ];
    let worker = Arc::new(Probe::default());
    let summary = run_all(
        config(temp.path()),
        specs.clone(),
        worker.clone(),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(summary.done, 3, "{:?}", summary.errors);
    let calls = worker.calls.lock().unwrap();
    assert_eq!(
        calls.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(),
        ["A", "B", "C"]
    );
    let token = calls[2]
        .1
        .split_once("token=")
        .unwrap()
        .1
        .split_once(">>>")
        .unwrap()
        .0;
    let expected = format!(
        "prompt C\n\n{DEPENDENCY_GUIDANCE}\n\n<<<hsk-dep id=A token={token}>>>\nchecks=unchecked clipped=false\nanswer A\n<<<end token={token}>>>\n\n<<<hsk-dep id=B token={token}>>>\nchecks=unchecked clipped=false\nanswer B\n<<<end token={token}>>>"
    );
    assert_eq!(calls[2].1, expected);
    assert_eq!(
        fs::read_to_string(temp.path().join("run/tasks/C/prompt.effective.txt")).unwrap(),
        expected
    );
    let original: TaskSpec =
        serde_json::from_slice(&fs::read(temp.path().join("run/tasks/C/spec.json")).unwrap())
            .unwrap();
    assert_eq!(original.prompt, "prompt C");
    artifacts(temp.path(), &specs);
}
#[tokio::test]
async fn diamond_middle_tasks_overlap_at_barrier() {
    let temp = tempfile::tempdir().unwrap();
    let specs = vec![
        spec(temp.path(), "D", &["B", "C"]),
        spec(temp.path(), "B", &["A"]),
        spec(temp.path(), "C", &["A"]),
        spec(temp.path(), "A", &[]),
    ];
    let worker = Arc::new(Probe {
        middle: Some(Barrier::new(2)),
        ..Default::default()
    });
    let summary = tokio::time::timeout(
        Duration::from_secs(3),
        run_all(
            config(temp.path()),
            specs,
            worker.clone(),
            CancellationToken::new(),
        ),
    )
    .await
    .unwrap();
    assert_eq!(summary.done, 4);
    let calls = worker.calls.lock().unwrap();
    assert_eq!(calls.first().unwrap().0, "A");
    assert_eq!(calls.last().unwrap().0, "D");
}
#[tokio::test]
async fn failure_cascades_but_independent_task_runs() {
    let temp = tempfile::tempdir().unwrap();
    let specs = vec![
        spec(temp.path(), "C", &["B"]),
        spec(temp.path(), "B", &["fail"]),
        spec(temp.path(), "fail", &[]),
        spec(temp.path(), "free", &[]),
    ];
    let worker = Arc::new(Probe::default());
    let summary = run_all(
        config(temp.path()),
        specs.clone(),
        worker.clone(),
        CancellationToken::new(),
    )
    .await;
    assert_eq!((summary.done, summary.failed, summary.cancelled), (1, 1, 2));
    for (id, dep) in [("B", "fail"), ("C", "B")] {
        let r = result(temp.path(), id);
        assert_eq!(r.status, Status::Cancelled);
        let e = r.error.unwrap();
        assert_eq!(e.kind, "dependency_failed");
        assert!(e.message.contains(dep));
    }
    assert_eq!(worker.calls.lock().unwrap().len(), 2);
    artifacts(temp.path(), &specs);
}
#[tokio::test]
async fn invalid_graphs_fail_every_task_with_accounting() {
    for cycle in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let specs = vec![
            spec(temp.path(), "A", &[if cycle { "B" } else { "missing" }]),
            spec(temp.path(), "B", &["A"]),
            spec(temp.path(), "free", &[]),
        ];
        let worker = Arc::new(Probe::default());
        let summary = run_all(
            config(temp.path()),
            specs.clone(),
            worker.clone(),
            CancellationToken::new(),
        )
        .await;
        assert_eq!(summary.failed, 3);
        assert!(summary.finished);
        assert!(!summary.errors.is_empty());
        for s in &specs {
            assert_eq!(
                result(temp.path(), &s.id).error.unwrap().kind,
                "invalid_graph"
            );
        }
        assert!(worker.calls.lock().unwrap().is_empty());
        artifacts(temp.path(), &specs);
    }
}
#[tokio::test]
async fn disabled_context_and_utf8_clipping() {
    for context in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let mut value = serde_json::to_value(spec(temp.path(), "B", &["A"])).unwrap();
        value["context_from_deps"] = json!(context);
        let specs = vec![
            spec(temp.path(), "A", &[]),
            serde_json::from_value(value).unwrap(),
        ];
        fs::write(
            temp.path().join("mirror.txt"),
            format!("{}€tail", "x".repeat(7_999)),
        )
        .unwrap();
        let worker = Arc::new(Probe {
            long: true,
            files: vec!["mirror.txt".into()],
            ..Default::default()
        });
        assert_eq!(
            run_all(
                config(temp.path()),
                specs,
                worker.clone(),
                CancellationToken::new()
            )
            .await
            .done,
            2
        );
        let calls = worker.calls.lock().unwrap();
        let prompt = &calls[1].1;
        if context {
            assert!(prompt.contains("checks=unchecked clipped=true"));
            assert!(prompt.contains("[clipped]"));
            assert_eq!(prompt.matches("€tail").count(), 1);
            assert!(prompt.contains("File: mirror.txt\n[same clipped excerpt as answer]"));
            assert!(!prompt.contains('�'));
        } else {
            assert_eq!(prompt, "prompt B");
        }
    }
}

#[test]
fn excerpt_respects_utf8_and_byte_budget_at_both_ends() {
    let text = format!("A{}Z", "🦀".repeat(3_000));
    for budget in [0, 1, 12, 13, 15, 100, 7_999, 8_000, 20_000] {
        let (answer, clipped) = dependency_excerpt(&text, budget);
        assert!(clipped && answer.len() <= budget.min(8_000));
        if budget >= 13 {
            assert!(answer.starts_with('A') && answer.ends_with('Z'));
            assert!(answer.contains("[clipped]"));
            assert!(!answer.contains('�'));
        } else {
            assert!(answer.is_empty());
        }
    }
    let exact = "🦀".repeat(2_000);
    assert_eq!(
        dependency_excerpt(&format!("{exact}Z"), 16),
        ("🦀\n[clipped]\nZ".into(), true)
    );
    assert_eq!(dependency_excerpt(&exact, 8_000), (exact, false));
}

#[tokio::test]
async fn handoff_distinguishes_checked_sources_without_repeating_answers_or_private_checks() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let a = spec(root, "A", &[]);
    let mut b = spec(root, "B", &[]);
    let mut c = spec(root, "C", &[]);
    let path = PathBuf::from("output.md");
    fs::write(root.join(&path), "answer A").unwrap();
    b.accept
        .push(hsk_types::AcceptCheck::FileExists { path: path.clone() });
    c.accept.push(hsk_types::AcceptCheck::MustMatch {
        path: path.clone(),
        pattern: "answer A|HIDDEN_PATTERN".into(),
    });
    let worker = Arc::new(Probe {
        files: vec![path],
        ..Default::default()
    });
    let task = spec(root, "D", &["A", "B", "C"]);
    let summary = run_all(
        config(root),
        vec![a, b, c, task],
        worker,
        CancellationToken::new(),
    )
    .await;
    assert_eq!(summary.done, 4, "{:?}", summary.errors);
    let prompt = fs::read_to_string(root.join("run/tasks/D/prompt.effective.txt")).unwrap();
    let first = prompt.split_once("<<<end").unwrap().0;
    assert_eq!(first.matches("answer A").count(), 1);
    assert!(first.contains("File: output.md\n[same as answer]"));
    assert!(prompt.contains("checks=unchecked clipped=false\nanswer A"));
    assert!(prompt.contains("checks=basic clipped=false\nanswer B"));
    assert!(prompt.contains("checks=pattern clipped=false\nanswer C"));
    assert_eq!(prompt.matches(DEPENDENCY_GUIDANCE).count(), 1);
    assert!(!prompt.contains("HIDDEN_PATTERN"));
}

#[tokio::test]
async fn retry_success_releases_dependent_only_after_final_outcome() {
    let temp = tempfile::tempdir().unwrap();
    let specs = vec![
        spec(temp.path(), "B", &["retry"]),
        spec(temp.path(), "retry", &[]),
    ];
    let worker = Arc::new(Probe::default());
    assert_eq!(
        run_all(
            config(temp.path()),
            specs.clone(),
            worker.clone(),
            CancellationToken::new()
        )
        .await
        .done,
        2
    );
    assert_eq!(
        worker
            .calls
            .lock()
            .unwrap()
            .iter()
            .map(|x| x.0.clone())
            .collect::<Vec<_>>(),
        ["retry", "retry", "B"]
    );
    artifacts(temp.path(), &specs);
}
#[tokio::test]
async fn blocked_status_and_cancel_or_deadline_accounting() {
    for deadline in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let specs = vec![spec(temp.path(), "B", &["A"]), spec(temp.path(), "A", &[])];
        let worker = Arc::new(Probe {
            hold: true,
            ..Default::default()
        });
        let token = CancellationToken::new();
        let mut cfg = config(temp.path());
        if deadline {
            cfg.run_deadline_secs = Some(1);
        }
        let run = tokio::spawn(run_all(cfg, specs.clone(), worker.clone(), token.clone()));
        tokio::time::timeout(Duration::from_secs(2), worker.started.notified())
            .await
            .unwrap();
        let summary = serde_json::to_value(summarize(temp.path().join("run"))).unwrap();
        assert_eq!(summary["blocked"], 1);
        if !deadline {
            token.cancel();
        }
        let summary = tokio::time::timeout(Duration::from_secs(3), run)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(summary.cancelled, 2);
        assert_eq!(result(temp.path(), "B").error.unwrap().kind, "cancelled");
        assert_eq!(serde_json::to_value(summary).unwrap()["blocked"], 0);
        artifacts(temp.path(), &specs);
    }
}

#[tokio::test]
async fn dependency_blocks_have_per_run_random_fences() {
    let mut tokens = vec![];
    for _ in 0..2 {
        let temp = tempfile::tempdir().unwrap();
        let worker = Arc::new(Probe::default());
        run_all(
            config(temp.path()),
            vec![spec(temp.path(), "A", &[]), spec(temp.path(), "B", &["A"])],
            worker.clone(),
            CancellationToken::new(),
        )
        .await;
        let calls = worker.calls.lock().unwrap();
        let text = &calls.iter().find(|(id, _)| id == "B").unwrap().1;
        let token = text
            .split_once("<<<hsk-dep id=A token=")
            .expect("fenced block")
            .1
            .split_once(">>>")
            .unwrap()
            .0;
        assert_eq!(token.len(), 16);
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(text.contains(&format!("<<<end token={token}>>>")));
        tokens.push(token.to_owned());
    }
    assert_ne!(tokens[0], tokens[1]);
}

#[tokio::test]
async fn retry_exhaustion_and_panicked_dependencies_cancel_descendants() {
    for dependency in ["exhaust", "panic"] {
        let temp = tempfile::tempdir().unwrap();
        let worker = Arc::new(Probe::default());
        let specs = vec![
            spec(temp.path(), dependency, &[]),
            spec(temp.path(), "child", &[dependency]),
            spec(temp.path(), "grandchild", &["child"]),
        ];
        let summary = run_all(
            config(temp.path()),
            specs.clone(),
            worker.clone(),
            CancellationToken::new(),
        )
        .await;
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.cancelled, 2);
        for id in ["child", "grandchild"] {
            assert_eq!(
                result(temp.path(), id).error.unwrap().kind,
                "dependency_failed"
            );
            assert!(
                !worker
                    .calls
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(name, _)| name == id)
            );
        }
        if dependency == "exhaust" {
            assert_eq!(worker.attempts.lock().unwrap()[dependency], 2);
        } else {
            assert_eq!(result(temp.path(), dependency).error.unwrap().kind, "panic");
        }
        artifacts(temp.path(), &specs);
    }
}

#[tokio::test]
async fn cancel_while_dependency_is_queued_for_retry() {
    let temp = tempfile::tempdir().unwrap();
    let worker = Arc::new(Probe::default());
    let mut independent = spec(temp.path(), "blocker", &[]);
    independent.route.model = "other".into();
    let specs = vec![
        spec(temp.path(), "retry", &[]),
        independent,
        spec(temp.path(), "child", &["retry"]),
    ];
    let cancel = CancellationToken::new();
    let mut cfg = config(temp.path());
    cfg.concurrency = 1;
    let job = tokio::spawn(run_all(cfg, specs.clone(), worker.clone(), cancel.clone()));
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let notified = worker.started.notified();
            if worker
                .calls
                .lock()
                .unwrap()
                .iter()
                .any(|(id, _)| id == "blocker")
            {
                break;
            }
            notified.await;
        }
    })
    .await
    .unwrap();
    cancel.cancel();
    let summary = tokio::time::timeout(Duration::from_secs(2), job)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(summary.cancelled, 3);
    assert_eq!(worker.attempts.lock().unwrap()["retry"], 1);
    assert!(
        !worker
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|(id, _)| id == "child")
    );
    assert_eq!(result(temp.path(), "child").status, Status::Cancelled);
    artifacts(temp.path(), &specs);
}

#[tokio::test]
async fn acceptance_is_supervised_and_blocks_dependents() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join("output.md"),
        "Key point one from notes-a.md\n",
    )
    .unwrap();
    let mut value = serde_json::to_value(spec(temp.path(), "A", &[])).unwrap();
    value["accept"] = json!([{"type":"file_exists","path":"output.md"},
        {"type":"no_placeholders","path":"output.md"}]);
    let worker = Arc::new(Probe::default());
    let summary = run_all(
        config(temp.path()),
        vec![
            serde_json::from_value(value).unwrap(),
            spec(temp.path(), "B", &["A"]),
        ],
        worker.clone(),
        CancellationToken::new(),
    )
    .await;
    let a = serde_json::to_value(result(temp.path(), "A")).unwrap();
    assert_eq!(a["status"], "done");
    assert_eq!(a["accepted"], false);
    let check: Value =
        serde_json::from_slice(&fs::read(temp.path().join("run/tasks/A/acceptance.json")).unwrap())
            .unwrap();
    assert_eq!(check["passed"], false);
    assert_eq!(check["checks"][1]["kind"], "no_placeholders");
    assert_eq!(
        result(temp.path(), "B").error.as_ref().unwrap().kind,
        "dependency_failed"
    );
    assert!(
        result(temp.path(), "B")
            .error
            .unwrap()
            .message
            .contains("no_placeholders")
    );
    assert_eq!(worker.calls.lock().unwrap().len(), 1);
    assert_eq!(serde_json::to_value(&summary).unwrap()["not_accepted"], 1);
    assert_eq!(summary, summarize(temp.path().join("run")));
    let receipt: Value =
        serde_json::from_slice(&fs::read(temp.path().join("run/tasks/A/receipt.json")).unwrap())
            .unwrap();
    assert_eq!(receipt["accepted"], false);
    let ledger = fs::read_to_string(temp.path().join("run/run.jsonl")).unwrap();
    assert!(
        ledger
            .lines()
            .map(|s| serde_json::from_str::<Value>(s).unwrap())
            .any(|v| v["type"] == "task_finished" && v["task_id"] == "A" && v["accepted"] == false)
    );
}

#[tokio::test]
async fn dependencies_include_jailed_files_in_written_order() {
    let temp = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("secret"), "OUTSIDE SECRET").unwrap();
    std::os::unix::fs::symlink(outside.path().join("secret"), temp.path().join("escape")).unwrap();
    fs::write(temp.path().join("b.md"), "actual upstream content B").unwrap();
    fs::write(
        temp.path().join("a.md"),
        format!("{}€tail", "a".repeat(7999)),
    )
    .unwrap();
    fs::write(temp.path().join("fifth"), "MUST NOT INCLUDE FIFTH").unwrap();
    let worker = Arc::new(Probe {
        files: vec![
            "b.md".into(),
            "a.md".into(),
            "escape".into(),
            "missing".into(),
            "fifth".into(),
        ],
        ..Default::default()
    });
    run_all(
        config(temp.path()),
        vec![spec(temp.path(), "A", &[]), spec(temp.path(), "B", &["A"])],
        worker.clone(),
        CancellationToken::new(),
    )
    .await;
    let calls = worker.calls.lock().unwrap();
    let prompt = &calls[1].1;
    assert!(prompt.contains("actual upstream content B"));
    assert!(prompt.find("answer A").unwrap() < prompt.find("b.md").unwrap());
    assert!(prompt.find("b.md").unwrap() < prompt.find("a.md").unwrap());
    assert!(prompt.contains(&"a".repeat(3900)));
    assert!(prompt.contains("[clipped]"));
    assert!(prompt.contains("€tail"));
    assert!(!prompt.contains('�'));
    assert!(prompt.contains("[additional files omitted]"));
    assert!(!prompt.contains("OUTSIDE SECRET"));
    assert!(!prompt.contains("MUST NOT INCLUDE FIFTH"));
    assert!(prompt.contains("unavailable"));
}

#[tokio::test]
async fn route_cooldown() {
    use hsk_llm::{ChatClient, ChatRequest, ClientConfig, RetryPolicy};
    use hsk_mock::{FaultConfig, MockConfig, MockServer};
    struct Limited {
        starts: Mutex<Vec<(String, std::time::Instant)>>,
    }
    #[async_trait]
    impl Worker for Limited {
        async fn run(&self, task: TaskSpec, _: PathBuf, _: CancellationToken) -> TaskResult {
            self.starts
                .lock()
                .unwrap()
                .push((task.id.clone(), std::time::Instant::now()));
            let client = ChatClient::new(
                &task.route.base_url,
                None,
                ClientConfig {
                    retry: RetryPolicy {
                        max_attempts: 1,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .unwrap();
            let response = client
                .chat(&ChatRequest {
                    model: task.route.model.clone(),
                    messages: vec![],
                    tools: vec![],
                    temperature: None,
                    max_tokens: None,
                })
                .await;
            let error = response.err().map(|e| json!({"kind":"model","message":e.to_string(),"retryable":true,"retry_after_ms": match e { hsk_llm::LlmError::RateLimited{retry_after_ms} => retry_after_ms, _ => None }}));
            serde_json::from_value(json!({"task_id":task.id,"status":if error.is_some(){"failed"}else{"done"},"turns":1,"usage":{"prompt_tokens":0,"completion_tokens":0,"total_tokens":0},"started_at":now_rfc3339(),"ended_at":now_rfc3339(),"wall_ms":0,"error":error})).unwrap()
        }
        fn info(&self) -> WorkerInfo {
            Probe::default().info()
        }
    }
    let slow = MockServer::start(MockConfig {
        status_sequence: vec![429, 200],
        faults: FaultConfig {
            retry_after_secs: 1,
            ..Default::default()
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let other = MockServer::start(MockConfig::default()).await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut a = spec(root.path(), "a", &[]);
    a.route.base_url = slow.base_url().into();
    let mut b = a.clone();
    b.id = "b".into();
    let mut c = a.clone();
    c.id = "c".into();
    c.route.base_url = other.base_url().into();
    let worker = Arc::new(Limited {
        starts: Mutex::new(vec![]),
    });
    let mut cfg = config(root.path());
    cfg.concurrency = 1;
    let summary = run_all(cfg, vec![a, b, c], worker.clone(), CancellationToken::new()).await;
    assert_eq!(summary.done, 3);
    let starts = worker.starts.lock().unwrap();
    let first = starts[0].1;
    assert!(
        starts
            .iter()
            .filter(|(id, _)| id == "a")
            .nth(1)
            .unwrap()
            .1
            .duration_since(first)
            >= Duration::from_secs(1)
    );
    assert!(
        starts
            .iter()
            .find(|(id, _)| id == "b")
            .unwrap()
            .1
            .duration_since(first)
            >= Duration::from_secs(1)
    );
    assert!(
        starts
            .iter()
            .find(|(id, _)| id == "c")
            .unwrap()
            .1
            .duration_since(first)
            < Duration::from_secs(1)
    );
}

#[tokio::test]
async fn inconclusive_allows_dependents_and_persists() {
    let mock = hsk_mock::MockServer::start(hsk_mock::MockConfig {
        default_answer: "prose only".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("out"), "real evidence").unwrap();
    let mut a = spec(temp.path(), "a", &[]);
    a.result_file = Some("out".into());
    a.accept = vec![hsk_types::AcceptCheck::Judge {
        route: hsk_types::ModelRoute {
            base_url: mock.base_url().into(),
            model: "judge".into(),
            api_key_env: None,
        },
        criteria: "correct".into(),
        inputs: vec![],
    }];
    let summary = run_all(
        config(temp.path()),
        vec![a, spec(temp.path(), "b", &["a"])],
        Arc::new(Probe::default()),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(summary.done, 2);
    assert_eq!(summary.inconclusive, 1);
    assert_eq!(summary.not_accepted, 0);
    let prompt = fs::read_to_string(temp.path().join("run/tasks/b/prompt.effective.txt")).unwrap();
    assert!(prompt.contains("checks=inconclusive clipped=false\nanswer a"));
    assert!(!prompt.contains("prose only"));
    let result = result(temp.path(), "a");
    assert_eq!(result.accepted, None);
    assert!(
        result
            .acceptance_note
            .unwrap()
            .starts_with("judge inconclusive:")
    );
    let report: Value =
        serde_json::from_slice(&fs::read(temp.path().join("run/tasks/a/acceptance.json")).unwrap())
            .unwrap();
    assert_eq!(report["outcome"], "inconclusive");
    assert_eq!(report["checks"][0]["raw_reply"], "prose only");
    assert_eq!(summary, summarize(temp.path().join("run")));
}

#[tokio::test]
async fn cancel_during_cooldown_reports_live_blocked() {
    let temp = tempfile::tempdir().unwrap();
    let token = CancellationToken::new();
    let mut cfg = config(temp.path());
    cfg.concurrency = 1;
    let job = tokio::spawn(run_all(
        cfg,
        vec![spec(temp.path(), "retry", &[])],
        Arc::new(Probe::default()),
        token.clone(),
    ));
    tokio::time::timeout(Duration::from_millis(500), async {
        loop {
            let summary = summarize(temp.path().join("run"));
            if summary.blocked == 1 {
                assert_eq!(summary.completed, 0);
                assert!(summary.cooldowns["retry"].contains("rate limited"));
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    token.cancel();
    let summary = tokio::time::timeout(Duration::from_millis(500), job)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(summary.cancelled, 1);
}
