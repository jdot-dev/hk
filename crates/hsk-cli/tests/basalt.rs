//! Exercise both local transports and the real CLI, with no model or user configuration.
use axum::{
    Json, Router,
    body::Bytes,
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Redirect},
};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::symlink,
    path::Path,
    process::{Command, Output},
    sync::{Arc, Mutex},
};
use tempfile::tempdir;

const MODEL: &str = "qwen4-basalt-test";
const KEY: &str = "synthetic-private-key";
const RUN: &[&str] = &[
    "run",
    "--tasks",
    "tasks.jsonl",
    "--out",
    "out",
    "--concurrency",
    "8",
];

fn cli(root: &Path, url: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hk"));
    cmd.current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("TEST_KEY", KEY)
        .env("IGNORED", "task-secret")
        .args(["basalt", "--base-url", url]);
    cmd
}

fn ok(out: Output) -> String {
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(!text.contains(KEY) && !text.contains("sensitive"));
    text
}

fn json_out(out: Output) -> Value {
    serde_json::from_str(&ok(out)).unwrap()
}

fn spec(root: &Path, id: &str) -> Value {
    let workdir = root.join(id);
    fs::create_dir_all(&workdir).unwrap();
    json!({
        "id": id, "prompt":format!("Give {id}"), "workdir":workdir, "result_file":"result.txt",
        "route":{"model":"auto", "base_url":"http://unused.invalid", "api_key_env":"IGNORED"},
        "policy":{"name":"worker","system_prompt":"Answer exactly."}, "limits":{"wall_clock_secs":5},
        "accept":[{"type":"must_match","path":"result.txt","pattern":"^GOOD$"}]
    })
}

fn plan(root: &Path, specs: &[Value]) {
    fs::write(
        root.join("tasks.jsonl"),
        specs
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
}

type Seen = Arc<Mutex<Vec<String>>>;

async fn fixture(case: &'static str) -> (String, Seen) {
    let calls = Seen::default();
    let log = calls.clone();
    let app = Router::new().fallback(move |uri: Uri, headers: HeaderMap, body: Bytes| {
        let log = log.clone();
        async move {
            let path = uri.path();
            log.lock().unwrap().push(path.to_owned());
            if case == "swap" {
                assert_eq!(headers["authorization"], format!("Bearer {KEY}"));
            } else {
                assert!(headers.get("authorization").is_none());
            }
            if case == "redirect" {
                return Redirect::temporary("/redirected").into_response();
            }
            let status = if case == "cold" { "unloaded" } else { "loaded" };
            let owner = if case == "swap" { "llama-swap" } else { "basalt" };
            let seen_model = if case == "changed" { "other" } else { MODEL };
            let response = match path {
                "/v1/models" => json!({"data":[
                    {"id":MODEL,"owned_by":owner,"status":{"value":status},"context_length":524288},
                    {"id":"basalt-cold","owned_by":"llama-swap","status":{"value":if case=="multiple" {"loaded"} else {"unloaded"}}},
                    {"id":"notbasalt","owned_by":"llama-swap","status":{"value":"loaded"}},
                    {"id":"../basalt","owned_by":"llama-swap","status":{"value":"loaded"}},
                    {"id":"basalt","owned_by":"other","status":{"value":"loaded"}}
                ]}),
                "/v1/status" | "/upstream/qwen4-basalt-test/v1/status" => {
                    assert_eq!(path.starts_with("/upstream/"),case=="swap");
                    let count = log.lock().unwrap().iter().filter(|p| p.ends_with("/status")).count();
                    json!({"service":if case=="wrong" {"other"} else {"basalt"}, "model":seen_model,
                        "engine":"0.10.0", "loaded":true,"asleep":case=="asleep","loading":case=="loading",
                        "concurrency":{"serving":if case=="zero" {0} else {2},
                            "running":u64::from(case!="clears"), "queued":0},
                        "activity":{"in_flight":u64::from(case=="clears" && count==1),"unrelated":"sensitive"},
                        "history":"sensitive"})
                }
                "/metrics" | "/upstream/qwen4-basalt-test/metrics" => {
                    assert_eq!(path.starts_with("/upstream/"),case=="swap");
                    assert_eq!(uri.query(),Some("model=qwen4-basalt-test"));
                    if case == "retry" {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    json!({"engine":{"model":if case=="drift" {"other"} else {MODEL},"commit":"a4cfc94f79"},
                           "history":"sensitive","totals":{"since":10,"requests":22,"prompt":720,
                           "reused":100,"written":91,"prompt_ms":2.1,"decode_ms":9.5,"extra":"sensitive"}})
                }
                "/v1/chat/completions" => {
                    let request: Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(request["model"],MODEL);
                    if case == "retry" && log.lock().unwrap().iter().filter(|p| p.ends_with("/completions")).count() <= 3 {
                        return (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "0")]).into_response();
                    }
                    if request["messages"].to_string().contains("Give join") {
                        assert!(request["messages"].to_string().contains("GOOD"));
                    }
                    let mut reply=json!({"model":MODEL,"choices":[{"message":{"role":"assistant","content":"GOOD"},"finish_reason":"stop"}],
                           "usage":{"prompt_tokens":10,"completion_tokens":3,"total_tokens":13,
                                    "prompt_tokens_details":{"cached_tokens":4},
                                    "completion_tokens_details":{"reasoning_tokens":2}},
                           "timings":{"prompt_ms":1.25,"predicted_ms":4.5}});
                    if case=="partial" && request["messages"].to_string().contains("Give b") {
                        reply["usage"]=Value::Null;
                        reply["timings"]=Value::Null;
                    } else if case=="malformed" {
                        reply["usage"]["prompt_tokens_details"]["cached_tokens"]=json!(11);
                        reply["usage"]["completion_tokens_details"]=json!({"reasoning_tokens":"unknown"});
                        reply["timings"]=json!({"prompt_ms":-2,"predicted_ms":[]});
                    }
                    reply
                }
                _ => panic!("unexpected request to {path}"),
            };
            Json(response).into_response()
        }
    });
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", socket.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(socket, app).await.unwrap();
    });
    (url, calls)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn swap_admission_counts_only_this_run_and_supports_offline_replay() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let (url, calls) = fixture("swap").await;
    let invoke = || {
        let mut cmd = cli(root, &url);
        cmd.args(["--api-key-env", "TEST_KEY"]);
        cmd
    };
    let models = json_out(invoke().args(["models", "--json"]).output().unwrap());
    assert_eq!(models.as_array().unwrap().len(), 2);
    assert_eq!(models[1]["context_length"], 524288);
    assert_eq!(*calls.lock().unwrap(), ["/v1/models"]);
    let usage = json_out(invoke().args(["usage", "--json"]).output().unwrap());
    assert_eq!(usage["scope"], "all_clients");
    assert_eq!(usage["commit"], "a4cfc94f79");
    assert_eq!(usage["totals"]["requests"], 22);
    let mut join = spec(root, "join");
    join["depends_on"] = json!(["a", "b"]);
    plan(root, &[spec(root, "a"), spec(root, "b"), join]);
    let check = ok(invoke().args(RUN).arg("--check").output().unwrap());
    assert!(check.contains("requested=8  slots=2  concurrency=2"));
    assert!(!root.join("out").exists());
    assert!(
        calls
            .lock()
            .unwrap()
            .iter()
            .all(|path| !path.ends_with("completions"))
    );
    let output = ok(invoke().args(RUN).output().unwrap());
    assert!(output.contains("total=39"));
    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.ends_with("/completions"))
            .count(),
        3
    );
    for id in ["a", "b", "join"] {
        let dir = root.join("out/tasks").join(id);
        let stored = fs::read_to_string(dir.join("spec.json")).unwrap();
        assert!(
            !stored.contains(KEY)
                && !stored.contains("IGNORED")
                && !stored.contains("unused.invalid")
        );
        assert!(stored.contains("TEST_KEY") && stored.contains(&url));
        let receipt: Value =
            serde_json::from_slice(&fs::read(dir.join("receipt.json")).unwrap()).unwrap();
        assert_eq!(receipt["accepted"], true);
        assert_eq!(receipt["usage"]["total_tokens"], 13);
    }
    let offline = || {
        cli(root, "http://offline.invalid")
            .args(["usage", "--run", "out", "--json"])
            .output()
            .unwrap()
    };
    let report = json_out(offline());
    assert_eq!(report["scope"], "hk_run");
    assert_eq!(report["engine"], "0.10.0");
    assert_eq!(report["commit"], "a4cfc94f79");
    assert_eq!(report["concurrency"], 2);
    assert_eq!(report["served_models"], json!([MODEL]));
    assert_eq!(report["responses"], 3);
    assert_eq!(report["estimated_responses"], 0);
    assert_eq!(report["prompt_tokens"], 30);
    assert_eq!(report["cached_tokens"], 12);
    assert_eq!(report["completion_tokens"], 9);
    assert_eq!(report["reasoning_tokens"], 6);
    assert_eq!(report["total_tokens"], 39);
    assert_eq!(report["prompt_ms"], 3.75);
    assert_eq!(report["decode_ms"], 13.5);
    let events = root.join("out/tasks/a/events.jsonl");
    fs::rename(&events, root.join("events")).unwrap();
    symlink(root.join("events"), &events).unwrap();
    assert!(!offline().status.success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refuse_cold_ambiguous_mismatched_and_unready_routes() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    plan(root, &[spec(root, "a")]);
    for case in [
        "cold", "multiple", "wrong", "changed", "zero", "asleep", "loading", "redirect",
    ] {
        let (url, calls) = fixture(case).await;
        let out = cli(root, &url).args(RUN).output().unwrap();
        assert!(!out.status.success(), "{case}: {out:?}");
        let actual = calls.lock().unwrap();
        assert!(
            actual
                .iter()
                .all(|p| p == "/v1/models" || p == "/v1/status")
        );
        if matches!(case, "cold" | "multiple" | "redirect") {
            assert_eq!(*actual, ["/v1/models"]);
        }
        assert!(!root.join("out").exists());
    }
    let (url, _) = fixture("multiple").await;
    let output = cli(root, &url)
        .args(RUN)
        .args(["--model", MODEL, "--check"])
        .output()
        .unwrap();
    assert!(ok(output).contains(MODEL));
    let (url, calls) = fixture("drift").await;
    assert!(
        !cli(root, &url)
            .arg("usage")
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(!cli(root, &url).args(RUN).output().unwrap().status.success());
    assert!(!root.join("out").exists());
    assert!(
        calls
            .lock()
            .unwrap()
            .iter()
            .all(|p| !p.ends_with("/completions"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keep_estimated_and_unknown_subtotals_distinct_from_zero() {
    for case in ["partial", "malformed"] {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let (url, _) = fixture(case).await;
        plan(root, &[spec(root, "a"), spec(root, "b")]);
        ok(cli(root, &url).args(RUN).output().unwrap());
        let report = json_out(
            cli(root, &url)
                .args(["usage", "--run", "out", "--json"])
                .output()
                .unwrap(),
        );
        assert_eq!(report["responses"], 2);
        assert_eq!(report["estimated_responses"], u64::from(case == "partial"));
        assert!(report["total_tokens"].as_u64().unwrap() > 13);
        for key in [
            "cached_tokens",
            "reasoning_tokens",
            "prompt_ms",
            "decode_ms",
        ] {
            assert!(report.get(key).unwrap().is_null(), "{report:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refuse_remote_hosts_http_judges_and_escaping_paths_before_execution() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    for url in [
        "http://remote.invalid",
        "http://127.0.0.1@remote.invalid/v1",
        "http://127.0.0.1:1/v1?q=private",
        "http://127.0.0.1:1/v1#private",
        "https://localhost",
        "http://127.0.0.1:1/prefix",
    ] {
        let out = cli(root, url).arg("models").output().unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("loopback"));
    }
    let (url, seen) = fixture("direct").await;
    for name in ["token-value", "1key", "MISSING", "EMPTY"] {
        let output = cli(root, &url)
            .env("EMPTY", "")
            .args(["--api-key-env", name, "models"])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(!String::from_utf8_lossy(&output.stderr).contains(name));
    }
    assert!(seen.lock().unwrap().is_empty());
    let mut task = spec(root, "a");
    task["accept"] = json!([{"type":"judge","criteria":"A pass","inputs":["result.txt"],
                           "route":{"base_url":"http://unused.invalid","model":"other"}}]);
    plan(root, &[task]);
    let err = cli(root, &url).args(RUN).output().unwrap();
    assert!(!err.status.success() && String::from_utf8_lossy(&err.stderr).contains("HTTP judge"));
    let mut task = spec(root, "a");
    task["result_file"] = json!("../outside");
    plan(root, &[task]);
    assert!(!cli(root, &url).args(RUN).output().unwrap().status.success());
    let mut b = spec(root, "b");
    b["route"]["model"] = json!("other");
    plan(root, &[spec(root, "a"), b]);
    assert!(
        !cli(root, &url)
            .args(RUN)
            .arg("--check")
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .all(|p| !p.ends_with("completions"))
    );
    assert!(!root.join("out").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_wait_is_bounded_and_precedes_task_launch() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    plan(root, &[spec(root, "a")]);
    let (url, calls) = fixture("busy").await;
    let output = cli(root, &url)
        .args(RUN)
        .args(["--wait-idle", "1"])
        .output()
        .unwrap();
    assert!(
        !output.status.success()
            && String::from_utf8_lossy(&output.stderr).contains("no tasks started")
    );
    assert!(
        calls
            .lock()
            .unwrap()
            .iter()
            .all(|p| !p.ends_with("completions"))
    );
    assert!(!root.join("out").exists());
    let (url, calls) = fixture("clears").await;
    ok(cli(root, &url)
        .args(RUN)
        .args(["--wait-idle", "3"])
        .output()
        .unwrap());
    assert_eq!(
        *calls.lock().unwrap(),
        [
            "/v1/models",
            "/v1/status",
            "/v1/models",
            "/v1/status",
            "/metrics",
            "/v1/chat/completions"
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retries_count_each_worker_request_once_even_without_server_metrics() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let (url, calls) = fixture("retry").await;
    let mut a = spec(root, "a");
    a["metadata"] = json!({"hk.basalt.commit":"deadbeef"});
    plan(root, &[a]);
    ok(cli(root, &url)
        .args(RUN)
        .args(["--max-attempts", "2"])
        .output()
        .unwrap());
    let ledger = root.join("out/run.jsonl");
    let entries = fs::read_to_string(&ledger).unwrap();
    assert_eq!(entries.matches("task_started").count(), 2);
    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.ends_with("/completions"))
            .count(),
        4
    );
    let offline = || {
        cli(root, "http://offline.invalid")
            .args(["usage", "--run", "out", "--json"])
            .output()
            .unwrap()
    };
    let report = json_out(offline());
    assert!(report["commit"].is_null());
    assert_eq!(report["requests"], 2);
    assert_eq!(report["responses"], 1);
    assert_eq!(report["total_tokens"], 13);
    fs::write(
        &ledger,
        entries
            .lines()
            .filter(|s| !s.contains("run_finished"))
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    assert!(!offline().status.success());
}
