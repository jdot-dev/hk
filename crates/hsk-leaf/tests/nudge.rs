//! Write-deadline nudges against a reactive in-test model server.
//!
//! hsk-mock answers by assistant-message count, so it cannot react to a nudge. This server reads each
//! request and answers by behavior: `obedient` reads until told to write, `stubborn` ignores the soft
//! nudge and writes only when write_file is the sole tool, `defiant` never writes, `early` writes first.
use hsk_leaf::{EventSink, JsonlSink, LeafNote, NudgeKind, NudgeTrigger, run_task_outcome};
use hsk_llm::{ChatClient, ClientConfig};
use hsk_types::{AcceptCheck, Limits, ModelRoute, Policy, Status, TaskSpec, ToolName, WorkerEvent};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use tokio_util::sync::CancellationToken;

type Requests = Arc<Mutex<Vec<Value>>>;

async fn serve() -> (String, Requests) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests: Requests = Arc::default();
    let seen = requests.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                let (head_end, length) = loop {
                    let n = socket.read(&mut chunk).await.unwrap();
                    assert!(n > 0, "client closed early");
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
                        let length = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .map(|v| v.trim().parse::<usize>().unwrap())
                            .unwrap_or(0);
                        break (pos + 4, length);
                    }
                };
                while buf.len() < head_end + length {
                    let n = socket.read(&mut chunk).await.unwrap();
                    assert!(n > 0, "client closed early");
                    buf.extend_from_slice(&chunk[..n]);
                }
                let request: Value =
                    serde_json::from_slice(&buf[head_end..head_end + length]).unwrap();
                let body = respond(&request).to_string();
                seen.lock().unwrap().push(request);
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(reply.as_bytes()).await.unwrap();
                let _ = socket.shutdown().await;
            });
        }
    });
    (format!("http://{addr}/v1"), requests)
}

fn tool_names(request: &Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|t| {
                    t["function"]["name"]
                        .as_str()
                        .or(t["name"].as_str())
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn last_user(request: &Value) -> String {
    let messages = request["messages"].as_array().unwrap();
    match messages.last() {
        Some(m) if m["role"] == "user" => m["content"].as_str().unwrap_or("").to_owned(),
        _ => String::new(),
    }
}

fn has_written(request: &Value) -> bool {
    request["messages"].as_array().unwrap().iter().any(|m| {
        m["role"] == "assistant"
            && m["tool_calls"]
                .as_array()
                .is_some_and(|calls| calls.iter().any(|c| c["function"]["name"] == "write_file"))
    })
}

fn respond(request: &Value) -> Value {
    let mode = request["model"].as_str().unwrap_or("");
    let write_only = tool_names(request) == ["write_file"];
    let nudged = last_user(request).contains("Write deadline");
    let message = if has_written(request) {
        json!({"role":"assistant","content":"deliverable written"})
    } else {
        let write = match mode {
            "early" => true,
            "obedient" => nudged || write_only,
            "stubborn" => write_only,
            _ => false,
        };
        let (name, args) = if write {
            (
                "write_file",
                json!({"path":"root-cause.md","content":"# Root cause\nThe config default was wrong.\n"}),
            )
        } else {
            ("read_file", json!({"path":"input.txt"}))
        };
        json!({"role":"assistant","content":null,"tool_calls":[{
            "id": format!("call_{}", request["messages"].as_array().unwrap().len()),
            "type":"function",
            "function":{"name":name,"arguments":args.to_string()}
        }]})
    };
    json!({
        "id":"cmpl","object":"chat.completion","model":mode,
        "choices":[{"index":0,"message":message,"finish_reason":"stop"}],
        "usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}
    })
}

#[derive(Default)]
struct Sink {
    events: Vec<WorkerEvent>,
    notes: Vec<LeafNote>,
}
impl EventSink for Sink {
    fn emit(&mut self, ev: &WorkerEvent) {
        self.events.push(ev.clone());
    }
    fn note(&mut self, note: &LeafNote) {
        self.notes.push(note.clone());
    }
}

fn spec(root: &Path, base_url: &str, model: &str, max_turns: u32) -> TaskSpec {
    std::fs::write(root.join("input.txt"), "evidence line\n").unwrap();
    TaskSpec {
        accept: vec![
            AcceptCheck::FileExists {
                path: "root-cause.md".into(),
            },
            AcceptCheck::MinBytes {
                path: "./root-cause.md".into(),
                bytes: 10,
            },
        ],
        id: "rc".into(),
        prompt: "Find the root cause and write root-cause.md".into(),
        depends_on: vec![],
        context_from_deps: true,
        workdir: root.into(),
        policy: Policy {
            name: "test".into(),
            system_prompt: "Be useful".into(),
            tool_descriptions: BTreeMap::new(),
            temperature: Some(0.0),
            max_output_tokens: Some(100),
        },
        route: ModelRoute {
            base_url: base_url.into(),
            model: model.into(),
            api_key_env: None,
        },
        limits: Limits {
            max_turns,
            wall_clock_secs: 30,
            ..Default::default()
        },
        tools: vec![
            ToolName::ReadFile,
            ToolName::WriteFile,
            ToolName::ListDir,
            ToolName::Search,
        ],
        result_file: None,
        metadata: BTreeMap::new(),
    }
}

async fn run(spec: TaskSpec, sink: &mut dyn EventSink) -> hsk_leaf::LeafOutcome {
    let client = ChatClient::new(&spec.route.base_url, None, ClientConfig::default()).unwrap();
    run_task_outcome(spec, &client, sink, CancellationToken::new()).await
}

fn nudge_in(request: &Value) -> bool {
    request["messages"].as_array().unwrap().iter().any(|m| {
        m["role"] == "user"
            && m["content"]
                .as_str()
                .is_some_and(|c| c.contains("Write deadline") || c.contains("Final turn"))
    })
}

#[tokio::test]
async fn reader_is_nudged_then_writes() {
    let dir = tempfile::tempdir().unwrap();
    let (url, requests) = serve().await;
    let events_path = dir.path().join("events.jsonl");
    let work = dir.path().join("work");
    std::fs::create_dir(&work).unwrap();
    let mut sink = JsonlSink::new(&events_path).unwrap();
    let outcome = run(spec(&work, &url, "obedient", 5), &mut sink).await;
    assert!(sink.error().is_none());

    assert_eq!(outcome.result.status, Status::Done, "{:?}", outcome.result);
    assert_eq!(
        outcome.result.files_written,
        vec![PathBuf::from("root-cause.md")]
    );
    assert!(work.join("root-cause.md").is_file());
    assert_eq!(outcome.nudges.len(), 1);
    let nudge = &outcome.nudges[0];
    assert_eq!(nudge.kind, NudgeKind::WriteDeadline);
    assert_eq!(nudge.trigger, NudgeTrigger::Turns);
    // 60% of 5 turns: three used turns trigger the nudge before the fourth call.
    assert_eq!(nudge.turn, 4);
    assert_eq!(nudge.missing, vec![PathBuf::from("root-cause.md")]);

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    assert!(requests[..3].iter().all(|r| !nudge_in(r)));
    assert!(last_user(&requests[3]).contains("Write deadline"));
    assert!(last_user(&requests[3]).contains("root-cause.md"));
    // The soft nudge keeps every tool available.
    assert_eq!(tool_names(&requests[3]).len(), 4);

    let lines: Vec<Value> = std::fs::read_to_string(&events_path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let notes: Vec<&Value> = lines.iter().filter(|l| l["type"] == "leaf_nudge").collect();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0]["kind"], "write_deadline");
    assert_eq!(notes[0]["turn"], 4);
    // Every other line is still a valid WorkerEvent.
    for line in lines.iter().filter(|l| l["type"] != "leaf_nudge") {
        serde_json::from_value::<WorkerEvent>(line.clone()).unwrap();
    }
}

#[tokio::test]
async fn early_writer_is_never_nudged() {
    let dir = tempfile::tempdir().unwrap();
    let (url, requests) = serve().await;
    let mut sink = Sink::default();
    let outcome = run(spec(dir.path(), &url, "early", 5), &mut sink).await;
    assert_eq!(outcome.result.status, Status::Done);
    assert_eq!(outcome.result.turns, 2);
    assert!(outcome.nudges.is_empty());
    assert!(sink.notes.is_empty());
    assert!(requests.lock().unwrap().iter().all(|r| !nudge_in(r)));
}

#[tokio::test]
async fn stubborn_reader_gets_write_only_final_turn() {
    let dir = tempfile::tempdir().unwrap();
    let (url, requests) = serve().await;
    let mut sink = Sink::default();
    let outcome = run(spec(dir.path(), &url, "stubborn", 5), &mut sink).await;
    assert_eq!(outcome.result.status, Status::Done, "{:?}", outcome.result);
    assert_eq!(outcome.result.turns, 5);
    assert!(dir.path().join("root-cause.md").is_file());
    assert!(
        outcome
            .result
            .final_text
            .as_deref()
            .is_some_and(|t| t.contains("root-cause.md"))
    );
    let kinds: Vec<_> = outcome.nudges.iter().map(|n| (n.kind, n.turn)).collect();
    assert_eq!(
        kinds,
        vec![(NudgeKind::WriteDeadline, 4), (NudgeKind::ForcedWrite, 5)]
    );
    assert_eq!(outcome.nudges[1].trigger, NudgeTrigger::FinalTurn);
    assert_eq!(sink.notes.len(), 2);
    let requests = requests.lock().unwrap();
    assert_eq!(tool_names(&requests[3]).len(), 4);
    assert_eq!(tool_names(&requests[4]), vec!["write_file".to_owned()]);
    assert!(last_user(&requests[4]).contains("Final turn"));
}

#[tokio::test]
async fn final_turn_rejects_non_write_tools() {
    let dir = tempfile::tempdir().unwrap();
    let (url, _requests) = serve().await;
    let mut sink = Sink::default();
    let outcome = run(spec(dir.path(), &url, "defiant", 3), &mut sink).await;
    assert_eq!(outcome.result.status, Status::MaxTurns);
    assert!(sink.events.iter().any(|e| matches!(
        e,
        WorkerEvent::ToolRejected { turn: 3, reason, .. } if reason.contains("final write turn")
    )));
    // Read calls on earlier turns were executed normally.
    assert!(sink.events.iter().any(|e| matches!(
        e,
        WorkerEvent::ToolResult {
            turn: 2,
            ok: true,
            ..
        }
    )));
}

#[tokio::test]
async fn metadata_disables_or_rejects_settings() {
    let dir = tempfile::tempdir().unwrap();
    let (url, requests) = serve().await;
    let mut off = spec(dir.path(), &url, "defiant", 3);
    off.metadata.insert("leaf.nudge".into(), "off".into());
    let mut sink = Sink::default();
    let outcome = run(off, &mut sink).await;
    assert_eq!(outcome.result.status, Status::MaxTurns);
    assert!(outcome.nudges.is_empty());
    assert!(requests.lock().unwrap().iter().all(|r| !nudge_in(r)));

    let mut bad = spec(dir.path(), &url, "defiant", 3);
    bad.metadata
        .insert("leaf.nudge_turn_pct".into(), "250".into());
    let before = requests.lock().unwrap().len();
    let outcome = run(bad, &mut Sink::default()).await;
    assert_eq!(outcome.result.status, Status::Failed);
    assert_eq!(outcome.result.error.unwrap().kind, "invalid_spec");
    assert_eq!(requests.lock().unwrap().len(), before);
}

#[tokio::test]
async fn no_declared_outputs_means_no_nudge() {
    let dir = tempfile::tempdir().unwrap();
    let (url, _requests) = serve().await;
    let mut plain = spec(dir.path(), &url, "defiant", 3);
    plain.accept.clear();
    let outcome = run(plain, &mut Sink::default()).await;
    assert_eq!(outcome.result.status, Status::MaxTurns);
    assert!(outcome.nudges.is_empty());
}

#[test]
fn nudge_line_parses_as_typed_worker_event() {
    let note = LeafNote::LeafNudge(hsk_leaf::Nudge {
        ts: "2026-11-28T00:00:00Z".into(),
        task_id: "t".into(),
        turn: 7,
        kind: NudgeKind::WriteDeadline,
        trigger: NudgeTrigger::Turns,
        missing: vec!["root-cause.md".into()],
    });
    let line = serde_json::to_string(&note).unwrap();
    let ev: hsk_types::WorkerEvent = serde_json::from_str(&line).unwrap();
    match ev {
        hsk_types::WorkerEvent::LeafNudge {
            turn,
            kind,
            trigger,
            missing,
            ..
        } => {
            assert_eq!(turn, 7);
            assert_eq!(kind, "write_deadline");
            assert_eq!(trigger, "turns");
            assert_eq!(missing, vec![std::path::PathBuf::from("root-cause.md")]);
        }
        other => panic!("unexpected event: {other:?}"),
    }
}
