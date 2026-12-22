use hsk_leaf::{EventSink, JsonlSink, run_task};
use hsk_llm::{ChatClient, ClientConfig, RetryPolicy};
use hsk_mock::{FaultConfig, MockConfig, MockHandle, MockServer, MockToolCall, ScriptResponse};
use hsk_types::{Limits, ModelRoute, Policy, Status, TaskResult, TaskSpec, ToolName, WorkerEvent};
use serde_json::json;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Events(Vec<WorkerEvent>);
impl EventSink for Events {
    fn emit(&mut self, event: &WorkerEvent) {
        self.0.push(event.clone());
    }
}
fn spec(root: &Path, server: &MockHandle) -> TaskSpec {
    TaskSpec {
        accept: vec![],
        id: "test".into(),
        prompt: "Do the task".into(),
        workdir: root.into(),
        policy: Policy {
            name: "test".into(),
            system_prompt: "Be useful".into(),
            tool_descriptions: BTreeMap::new(),
            temperature: Some(0.0),
            max_output_tokens: Some(100),
        },
        route: ModelRoute {
            base_url: server.base_url().into(),
            model: "mock".into(),
            api_key_env: None,
        },
        limits: Limits {
            max_turns: 12,
            wall_clock_secs: 10,
            ..Default::default()
        },
        tools: vec![
            ToolName::WriteFile,
            ToolName::ReadFile,
            ToolName::ListDir,
            ToolName::Search,
        ],
        result_file: None,
        metadata: BTreeMap::new(),
        depends_on: vec![],
        context_from_deps: true,
    }
}
fn client(server: &MockHandle) -> ChatClient {
    ChatClient::new(
        server.base_url(),
        None,
        ClientConfig {
            retry: RetryPolicy {
                max_attempts: 3,
                base_ms: 1,
                max_ms: 2,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap()
}
fn call(name: &str, arguments: serde_json::Value) -> ScriptResponse {
    raw_call(name, &arguments.to_string())
}
fn raw_call(name: &str, arguments: &str) -> ScriptResponse {
    ScriptResponse::ToolCalls {
        tool_calls: vec![MockToolCall {
            id: format!("call_{name}"),
            name: name.into(),
            arguments: arguments.into(),
        }],
    }
}
async fn run(spec: TaskSpec, server: &MockHandle) -> (TaskResult, Events) {
    let mut events = Events::default();
    let result = run_task(spec, &client(server), &mut events, CancellationToken::new()).await;
    (result, events)
}
fn assert_terminal(events: &Events, status: Status) {
    assert!(matches!(
        events.0.first(),
        Some(WorkerEvent::Started { .. })
    ));
    assert!(matches!(events.0.last(), Some(WorkerEvent::Finished {status: s, ..}) if s == &status));
    assert_eq!(
        events
            .0
            .iter()
            .filter(|e| matches!(e, WorkerEvent::Finished { .. }))
            .count(),
        1
    );
}

#[tokio::test]
async fn single_turn_and_result_file() {
    let server = MockServer::start(MockConfig::default()).await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut task = spec(root.path(), &server);
    task.result_file = Some("nested/final.txt".into());
    let (result, events) = run(task, &server).await;
    assert_eq!(result.status, Status::Done);
    assert_eq!(result.turns, 1);
    assert_eq!(result.final_text.as_deref(), Some("mock final answer"));
    assert_eq!(
        result.files_written,
        vec![PathBuf::from("nested/final.txt")]
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("nested/final.txt")).unwrap(),
        "mock final answer"
    );
    assert_eq!(result.usage.total_tokens, 8);
    assert!(matches!(
        events.0.as_slice(),
        [
            WorkerEvent::Started { .. },
            WorkerEvent::ModelRequest {
                turn: 1,
                messages: 2,
                ..
            },
            WorkerEvent::ModelResponse { turn: 1, .. },
            WorkerEvent::Finished { .. }
        ]
    ));
    assert_terminal(&events, Status::Done);
}

#[tokio::test]
async fn scripted_all_tools_jsonl_and_deduplicated_writes() {
    let server = MockServer::start(MockConfig {
        script: vec![
            call(
                "write_file",
                json!({"path":"nested/file.txt","content":"hello world\nsecond line"}),
            ),
            call("read_file", json!({"path":"nested/file.txt"})),
            call("list_dir", json!({"path":"nested"})),
            call("search", json!({"pattern":"hello","path":"."})),
            call(
                "write_file",
                json!({"path":"nested/file.txt","content":"replacement"}),
            ),
            ScriptResponse::Text {
                content: "done".into(),
            },
        ],
        ..Default::default()
    })
    .await
    .unwrap();
    let root = tempfile::tempdir().unwrap();
    let logs = tempfile::tempdir().unwrap();
    let path = logs.path().join("events.jsonl");
    let mut sink = JsonlSink::new(&path).unwrap();
    let result = run_task(
        spec(root.path(), &server),
        &client(&server),
        &mut sink,
        CancellationToken::new(),
    )
    .await;
    assert!(sink.error().is_none());
    assert_eq!(result.status, Status::Done);
    assert_eq!(result.turns, 6);
    assert_eq!(result.files_written, vec![PathBuf::from("nested/file.txt")]);
    assert_eq!(
        std::fs::read_to_string(root.path().join("nested/file.txt")).unwrap(),
        "replacement"
    );
    let events = Events(
        std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<WorkerEvent>(line).unwrap())
            .collect(),
    );
    assert_terminal(&events, Status::Done);
    assert_eq!(events.0.len(), 24);
    for (index, group) in events.0[1..21].chunks(4).enumerate() {
        let turn = index as u32 + 1;
        assert!(
            matches!(&group[0], WorkerEvent::ModelRequest {turn:t,messages,..} if *t == turn && *messages == 2 + 2 * index as u32)
        );
        assert!(matches!(&group[1], WorkerEvent::ModelResponse {turn:t,..} if *t == turn));
        assert!(
            matches!(&group[2], WorkerEvent::ToolCall {turn:t,args_sha256,..} if *t == turn && args_sha256.len() == 64)
        );
        assert!(matches!(&group[3], WorkerEvent::ToolResult {turn:t,ok:true,..} if *t == turn));
    }
    // A reopened sink appends instead of truncating previous events.
    let before = std::fs::metadata(&path).unwrap().len();
    JsonlSink::new(&path)
        .unwrap()
        .emit(events.0.last().unwrap());
    assert!(std::fs::metadata(&path).unwrap().len() > before);
}

#[tokio::test]
async fn invalid_calls_return_results_and_continue() {
    let server = MockServer::start(MockConfig {
        script: vec![
            raw_call("read_file", "{bad json"),
            raw_call("read_file", "{}"),
            call("write_file", json!({"path":"blocked","content":"no"})),
            call("nonexistent", json!({})),
            call("read_file", json!({"path":"../escape"})),
        ],
        ..Default::default()
    })
    .await
    .unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut task = spec(root.path(), &server);
    task.tools = vec![ToolName::ReadFile];
    let (result, events) = run(task, &server).await;
    assert_eq!(result.status, Status::Done);
    assert_eq!(result.turns, 6);
    assert!(!root.path().join("blocked").exists());
    assert_eq!(
        events
            .0
            .iter()
            .filter(|e| matches!(e, WorkerEvent::ToolResult { ok: false, .. }))
            .count(),
        1
    );
    assert_eq!(
        events
            .0
            .iter()
            .filter(|event| serde_json::to_value(event).unwrap()["type"] == "tool_rejected")
            .count(),
        4
    );
    assert_terminal(&events, Status::Done);
}

#[tokio::test]
async fn turns_stop_before_another_call() {
    let server = MockServer::start(MockConfig {
        script: vec![call("list_dir", json!({"path":"."}))],
        ..Default::default()
    })
    .await
    .unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut task = spec(root.path(), &server);
    task.limits.max_turns = 1;
    let (result, events) = run(task.clone(), &server).await;
    assert_eq!(result.status, Status::MaxTurns);
    assert_eq!(result.turns, 1);
    assert_terminal(&events, Status::MaxTurns);
}

#[tokio::test]
async fn growing_history_uses_reported_prompt_plus_new_bytes() {
    let server = MockServer::start(MockConfig {
        script: vec![call("read_file", json!({"path":"large"}))],
        ..Default::default()
    })
    .await
    .unwrap();
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("large"), "a".repeat(6000)).unwrap();
    let mut task = spec(root.path(), &server);
    task.limits.token_budget = Some(5000);
    let (result, _) = run(task, &server).await;
    assert_eq!(result.status, Status::Done);
    assert_eq!(result.turns, 2);
}

#[tokio::test]
async fn timeout_and_cancellation_during_inflight_call() {
    let server = MockServer::start(MockConfig {
        latency_ms: 3000,
        ..Default::default()
    })
    .await
    .unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut task = spec(root.path(), &server);
    task.limits.wall_clock_secs = 1;
    let (result, events) = run(task.clone(), &server).await;
    assert_eq!(result.status, Status::TimedOut);
    assert_terminal(&events, Status::TimedOut);
    task.limits.wall_clock_secs = 10;
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let before = server.stats().requests_total;
    let trigger = async {
        tokio::time::timeout(Duration::from_secs(2), async {
            while server.stats().requests_total == before {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
        let fired = std::time::Instant::now();
        token.cancel();
        fired
    };
    let mut events = Events::default();
    let http = client(&server);
    let (result, fired) = tokio::join!(run_task(task, &http, &mut events, cancel), trigger);
    assert!(fired.elapsed() < Duration::from_millis(500));
    assert_eq!(result.status, Status::Cancelled);
    assert_terminal(&events, Status::Cancelled);
}

#[tokio::test]
async fn model_errors_preserve_retryability() {
    for (code, retryable, attempts) in [(400, false, 1), (500, true, 3)] {
        let server = MockServer::start(MockConfig {
            status_sequence: vec![code; 4],
            ..Default::default()
        })
        .await
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        let (result, events) = run(spec(root.path(), &server), &server).await;
        assert_eq!(result.status, Status::Failed);
        assert_eq!(result.error.unwrap().retryable, retryable);
        assert_eq!(server.stats().requests_total, attempts);
        assert_terminal(&events, Status::Failed);
    }
}

#[tokio::test]
async fn truncated_output_events_report_bounded_bytes() {
    let server = MockServer::start(MockConfig {
        script: vec![call("read_file", json!({"path":"large"}))],
        ..Default::default()
    })
    .await
    .unwrap();
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("large"), "é".repeat(1000)).unwrap();
    let mut task = spec(root.path(), &server);
    task.limits.max_tool_output_bytes = 64;
    let (result, events) = run(task, &server).await;
    assert_eq!(result.status, Status::Done);
    assert!(events.0.iter().any(|e| matches!(
        e,
            WorkerEvent::ToolResult { bytes, ok: true, .. } if *bytes <= 64
    )));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sixty_four_tasks_share_one_client_and_mock() {
    let server = MockServer::start(MockConfig {
        latency_ms: 100,
        ..Default::default()
    })
    .await
    .unwrap();
    let root = tempfile::tempdir().unwrap();
    let http = client(&server);
    let mut tasks = tokio::task::JoinSet::new();
    for index in 0..64 {
        let mut task = spec(root.path(), &server);
        task.id = format!("load-{index}");
        let http = http.clone();
        tasks.spawn(async move {
            let mut events = Events::default();
            let result = run_task(task, &http, &mut events, CancellationToken::new()).await;
            assert_terminal(&events, Status::Done);
            result
        });
    }
    while let Some(result) = tasks.join_next().await {
        assert_eq!(result.unwrap().status, Status::Done);
    }
    assert_eq!(server.stats().requests_total, 64);
    assert_eq!(server.stats().by_status.get(&200), Some(&64));
    assert!((1..=64).contains(&server.stats().peak_concurrent_requests));
}

#[tokio::test]
async fn invalid_spec_and_pre_cancelled_task_do_not_call_model() {
    let server = MockServer::start(MockConfig::default()).await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut task = spec(root.path(), &server);
    task.id = "invalid id".into();
    let (result, events) = run(task, &server).await;
    assert_eq!(result.status, Status::Failed);
    assert_eq!(result.error.unwrap().kind, "invalid_spec");
    assert_terminal(&events, Status::Failed);
    let token = CancellationToken::new();
    token.cancel();
    let result = run_task(
        spec(root.path(), &server),
        &client(&server),
        &mut Events::default(),
        token,
    )
    .await;
    assert_eq!(result.status, Status::Cancelled);
    assert_eq!(server.stats().requests_total, 0);
}

#[tokio::test]
async fn missing_usage_is_conservatively_accounted() {
    let server = MockServer::start(MockConfig {
        include_usage: false,
        ..Default::default()
    })
    .await
    .unwrap();
    let root = tempfile::tempdir().unwrap();
    let (result, _) = run(spec(root.path(), &server), &server).await;
    assert_eq!(result.status, Status::Done);
    assert!(result.usage.prompt_tokens > 0);
    assert!(result.usage.completion_tokens > 0);
}

#[cfg(unix)]
#[tokio::test]
async fn result_file_cannot_escape_through_symlink() {
    let server = MockServer::start(MockConfig::default()).await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("link")).unwrap();
    let mut task = spec(root.path(), &server);
    task.result_file = Some("link/result".into());
    let (result, events) = run(task, &server).await;
    assert_eq!(result.status, Status::Failed);
    assert_eq!(result.error.unwrap().kind, "result_file");
    assert!(!outside.path().join("result").exists());
    assert_eq!(server.stats().requests_total, 0);
    assert_terminal(&events, Status::Failed);
}

#[tokio::test]
async fn persistent_fault_configuration_is_retryable() {
    let server = MockServer::start(MockConfig {
        faults: FaultConfig {
            server_error_probability: 1.0,
            ..Default::default()
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let root = tempfile::tempdir().unwrap();
    let (result, _) = run(spec(root.path(), &server), &server).await;
    assert_eq!(result.status, Status::Failed);
    assert!(result.error.unwrap().retryable);
    assert_eq!(server.stats().requests_total, 3);
}

#[tokio::test]
async fn incomplete_final_responses_fail_without_writing_result() {
    for (finish, content, kind, retryable) in [
        ("length", json!("partial"), "truncated_output", false),
        ("content_filter", json!("blocked"), "content_filter", false),
        ("stop", json!(null), "empty_response", true),
        ("stop", json!(" \n\t"), "empty_response", true),
    ] {
        let server = MockServer::start(MockConfig { script: vec![ScriptResponse::Raw {
            body: json!({"choices":[{"message":{"role":"assistant","content":content},"finish_reason":finish}]})
        }], ..Default::default() }).await.unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut task = spec(root.path(), &server);
        task.result_file = Some("answer".into());
        let (result, events) = run(task, &server).await;
        assert_eq!(result.status, Status::Failed, "{finish}");
        let error = result.error.unwrap();
        assert_eq!(error.kind, kind);
        assert_eq!(error.retryable, retryable);
        assert!(!root.path().join("answer").exists());
        assert_terminal(&events, Status::Failed);
    }
}

#[tokio::test]
async fn post_response_usage_can_exceed_budget() {
    let server = MockServer::start(MockConfig { script: vec![ScriptResponse::Raw {
        body: json!({"choices":[{"message":{"role":"assistant","content":"done"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":15000,"completion_tokens":1,"total_tokens":15001}})
    }], ..Default::default() }).await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut task = spec(root.path(), &server);
    task.limits.token_budget = Some(10_000);
    let (result, _) = run(task, &server).await;
    assert_eq!(result.status, Status::BudgetExceeded);
    assert_eq!(result.turns, 1);
    assert_eq!(result.usage.total_tokens, 15001);
}

#[tokio::test]
async fn library_request_uses_remaining_task_deadline() {
    let server = MockServer::start(MockConfig {
        latency_ms: 300,
        ..Default::default()
    })
    .await
    .unwrap();
    let root = tempfile::tempdir().unwrap();
    let http = ChatClient::new(
        server.base_url(),
        None,
        ClientConfig {
            timeout: Duration::from_millis(100),
            retry: RetryPolicy {
                max_attempts: 1,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    let result = run_task(
        spec(root.path(), &server),
        &http,
        &mut Events::default(),
        CancellationToken::new(),
    )
    .await;
    assert_eq!(result.status, Status::Done);
    assert_eq!(server.stats().requests_total, 1);
}

struct CancelOnTool {
    events: Events,
    cancel: CancellationToken,
}
impl EventSink for CancelOnTool {
    fn emit(&mut self, event: &WorkerEvent) {
        self.events.emit(event);
        if matches!(event, WorkerEvent::ToolCall { .. }) {
            self.cancel.cancel();
        }
    }
}

#[tokio::test]
async fn cancellation_during_tool_always_emits_failed_tool_result() {
    let server = MockServer::start(MockConfig {
        script: vec![call("search", json!({"pattern":"needle"}))],
        ..Default::default()
    })
    .await
    .unwrap();
    let root = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let mut sink = CancelOnTool {
        events: Events::default(),
        cancel: cancel.clone(),
    };
    let result = run_task(
        spec(root.path(), &server),
        &client(&server),
        &mut sink,
        cancel,
    )
    .await;
    assert_eq!(result.status, Status::Cancelled);
    assert!(sink.events.0.windows(2).any(|events| matches!(
        events,
        [
            WorkerEvent::ToolCall { .. },
            WorkerEvent::ToolResult { ok: false, .. }
        ]
    )));
    assert_terminal(&sink.events, Status::Cancelled);
}

#[tokio::test]
async fn worker_host_is_kernel_hostname() {
    let server = MockServer::start(MockConfig::default()).await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let (_, events) = run(spec(root.path(), &server), &server).await;
    let WorkerEvent::Started { worker, .. } = &events.0[0] else {
        panic!()
    };
    assert_eq!(
        worker.host,
        std::fs::read_to_string("/proc/sys/kernel/hostname")
            .unwrap()
            .trim()
    );
}

#[tokio::test]
async fn budget_caps_only_explicit_output_limit_and_refuses_tiny_remainders() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    for (output_limit, remainder) in [
        (None, 50),
        (Some(100), 50),
        (Some(20), 50),
        (Some(100), 15),
        (None, 15),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut task: TaskSpec = serde_json::from_value(json!({
            "id":"budget", "prompt":"hello", "workdir":root.path(),
            "policy":{"name":"test","system_prompt":"test", "max_output_tokens":output_limit},
            "route":{"model":"mock","base_url":format!("http://{}/v1",listener.local_addr().unwrap())}, "limits":{}
        })).unwrap();
        let messages =
            json!([{"role":"system","content":"test"},{"role":"user","content":"hello"}]);
        let reserve = (serde_json::to_vec(&messages).unwrap().len() as u64 + 2).div_ceil(3);
        task.limits.token_budget = Some(reserve + remainder);
        let http = ChatClient::new(&task.route.base_url, None, ClientConfig::default()).unwrap();
        let handler = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let (end, len) = loop {
                let mut buf = [0; 4096];
                let n = socket.read(&mut buf).await.unwrap();
                assert!(n > 0);
                bytes.extend_from_slice(&buf[..n]);
                if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&bytes[..end]).to_lowercase();
                    let len: usize = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .unwrap()
                        .trim()
                        .parse()
                        .unwrap();
                    break (end + 4, len);
                }
            };
            while bytes.len() < end + len {
                let mut buf = [0; 4096];
                let n = socket.read(&mut buf).await.unwrap();
                assert!(n > 0);
                bytes.extend_from_slice(&buf[..n]);
            }
            let request: serde_json::Value =
                serde_json::from_slice(&bytes[end..end + len]).unwrap();
            let body = r#"{"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}}"#;
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            request
        });
        let result = run_task(
            task,
            &http,
            &mut Events::default(),
            CancellationToken::new(),
        )
        .await;
        if remainder < 16 {
            assert_eq!(result.status, Status::BudgetExceeded);
            assert_eq!(result.turns, 0);
            handler.abort();
        } else {
            assert_eq!(result.status, Status::Done);
            let request = handler.await.unwrap();
            assert_eq!(
                request.get("max_tokens").cloned(),
                output_limit.map(|n| json!(n.min(remainder)))
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn failed_write_records_modified_path() {
    if std::env::var_os("HSK_TEST_FILE_LIMIT_CHILD").is_none() {
        let output = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "failed_write_records_modified_path",
                "--nocapture",
            ])
            .env("HSK_TEST_FILE_LIMIT_CHILD", "1")
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    use nix::sys::{
        resource::{Resource, setrlimit},
        signal::{SigSet, SigmaskHow, Signal, pthread_sigmask},
    };
    let server = MockServer::start(MockConfig {
        script: vec![call(
            "write_file",
            json!({"path":"existing","content":"replacement"}),
        )],
        ..Default::default()
    })
    .await
    .unwrap();
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("existing"), "original").unwrap();
    let mut blocked = SigSet::empty();
    blocked.add(Signal::SIGXFSZ);
    pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&blocked), None).unwrap();
    setrlimit(Resource::RLIMIT_FSIZE, 0, 0).unwrap();
    let (result, events) = run(spec(root.path(), &server), &server).await;
    assert_eq!(
        std::fs::metadata(root.path().join("existing"))
            .unwrap()
            .len(),
        0
    );
    assert!(
        events
            .0
            .iter()
            .any(|e| matches!(e, WorkerEvent::ToolResult { ok: false, .. }))
    );
    assert_eq!(result.files_written, vec![PathBuf::from("existing")]);
}

#[tokio::test]
async fn timeout_during_tool_always_emits_failed_tool_result() {
    struct PauseOnTool(Events, std::sync::Arc<tokio::sync::Notify>);
    impl EventSink for PauseOnTool {
        fn emit(&mut self, event: &WorkerEvent) {
            self.0.emit(event);
            if matches!(event, WorkerEvent::ToolCall { .. }) {
                tokio::time::pause();
                self.1.notify_one();
            }
        }
    }
    let server = MockServer::start(MockConfig {
        script: vec![call("search", json!({"pattern":"needle"}))],
        ..Default::default()
    })
    .await
    .unwrap();
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("long"), "a".repeat(1024 * 1024)).unwrap();
    let notify = std::sync::Arc::new(tokio::sync::Notify::new());
    let trigger = async {
        notify.notified().await;
        tokio::time::advance(Duration::from_secs(20)).await;
    };
    let mut sink = PauseOnTool(Events::default(), notify.clone());
    let http = client(&server);
    let (result, ()) = tokio::join!(
        run_task(
            spec(root.path(), &server),
            &http,
            &mut sink,
            CancellationToken::new()
        ),
        trigger
    );
    assert_eq!(result.status, Status::TimedOut);
    assert!(sink.0.0.windows(2).any(|events| matches!(
        events,
        [
            WorkerEvent::ToolCall { .. },
            WorkerEvent::ToolResult { ok: false, .. }
        ]
    )));
    assert_terminal(&sink.0, Status::TimedOut);
}

#[tokio::test]
async fn served_models_distinct_and_event_observed() {
    let server = MockServer::start(MockConfig {
        script: vec![
            call("list_dir", json!({"path":"."})),
            call("list_dir", json!({"path":"."})),
        ],
        ..Default::default()
    })
    .await
    .unwrap();
    let root = tempfile::tempdir().unwrap();
    let (result, events) = run(spec(root.path(), &server), &server).await;
    assert_eq!(
        serde_json::to_value(result).unwrap()["served_models"],
        json!(["mock"])
    );
    for event in events.0 {
        let v = serde_json::to_value(event).unwrap();
        if v["type"] == "model_response" {
            assert_eq!(v["served_model"], "mock");
        }
    }
}

#[tokio::test]
async fn served_models_first_use_order_and_absent_model() {
    let script=["backend/b","backend/a","backend/b"].into_iter().enumerate().map(|(i,model)|ScriptResponse::Raw {body:json!({"model":model,"choices":[{"message":if i<2 {json!({"role":"assistant","content":null,"tool_calls":[{"id":format!("call{i}"),"type":"function","function":{"name":"list_dir","arguments":"{\"path\":\".\"}"}}]})} else {json!({"role":"assistant","content":"done"})},"finish_reason":"stop"}]})}).collect();
    let mock = MockServer::start(MockConfig {
        script,
        ..Default::default()
    })
    .await
    .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let (result, events) = run(spec(temp.path(), &mock), &mock).await;
    assert_eq!(result.served_models, ["backend/b", "backend/a"]);
    let observed = events
        .0
        .iter()
        .filter_map(|e| {
            if let WorkerEvent::ModelResponse { served_model, .. } = e {
                served_model.clone()
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(observed, ["backend/b", "backend/a", "backend/b"]);
    let mock = MockServer::start(MockConfig {
        script: vec![ScriptResponse::Raw {
            body: json!({"choices":[{"message":{"role":"assistant","content":"done"}}]}),
        }],
        ..Default::default()
    })
    .await
    .unwrap();
    let (result, _) = run(spec(temp.path(), &mock), &mock).await;
    assert!(result.served_models.is_empty());
}

#[tokio::test]
async fn leaf_preserves_retry_after() {
    let server = MockServer::start(MockConfig {
        status_sequence: vec![429],
        faults: hsk_mock::FaultConfig {
            retry_after_secs: 38,
            ..Default::default()
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let root = tempfile::tempdir().unwrap();
    let (result, _) = run(spec(root.path(), &server), &server).await;
    assert_eq!(result.error.unwrap().retry_after_ms, Some(38_000));
    assert_eq!(server.stats().requests_total, 1);
}
