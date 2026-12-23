//! End-to-end Free Swarm tests. Every model and gateway here is a loopback fixture.
#![forbid(unsafe_code)]
use axum::{
    Json, Router,
    body::Bytes,
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Redirect},
};
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tempfile::tempdir;

#[path = "free_swarm/clients.rs"]
mod clients;

const LOCAL: &str = "test-basalt";
const CLOUD: &str = "openrouter/studio/model:free";
const SECOND: &str = "opencode-zen/worker-free";
const KEY: &str = "synthetic-key-only";
const RUN: &[&str] = &["swarm", "run", "plan", "--out", "out", "--json"];
const CLOUD_RUN: &[&str] = &[
    "swarm",
    "run",
    "plan",
    "--out",
    "out",
    "--allow-cloud",
    "--json",
];
const STATUS: &[&str] = &["status", "out", "--json"];
const RESUME: &[&str] = &["swarm", "resume", "out", "--json"];
const REVIEW: &[&str] = &["swarm", "review", "out"];

#[derive(Default, Clone)]
struct Endpoint {
    url: String,
    posts: Arc<Mutex<Vec<Value>>>,
    gets: Arc<AtomicUsize>,
    busy: Arc<AtomicBool>,
    active: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
}

impl Endpoint {
    fn provider(&self, cloud: bool) -> Value {
        if cloud {
            json!({"name":"cloud","kind":"omniroute","api_key_env":"ROUTER_TOKEN","base_url":self.url,
                "slots":1,"quota":{"requests":10,"window_secs":86400},
                "models":[{"id":CLOUD,"capabilities":["review","cloud-only"]}]})
        } else {
            json!({"name":"local","kind":"basalt","base_url":self.url,"slots":4,
                "models":[{"id":"auto","capabilities":["review","local-only"]}]})
        }
    }
    fn count(&self) -> usize {
        self.posts.lock().unwrap().len()
    }
    fn calls(&self) -> Vec<Value> {
        self.posts.lock().unwrap().clone()
    }
}

async fn server(case: &'static str) -> Endpoint {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = Endpoint {
        url: format!("http://{}/v1", listener.local_addr().unwrap()),
        ..Default::default()
    };
    let service = endpoint.clone();
    let app = Router::new().fallback(move |uri: Uri, headers: HeaderMap, body: Bytes| {
        respond(case, service.clone(), uri, headers, body)
    });
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    endpoint
}

async fn respond(
    case: &str,
    ep: Endpoint,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    let auth = headers.get("authorization").is_some();
    if auth {
        assert_eq!(headers["authorization"], format!("Bearer {KEY}"));
    }
    let response = match uri.path() {
        "/v1/models" => {
            ep.gets.fetch_add(1, Ordering::SeqCst);
            let price = if case == "paid" || case == "price-change" && ep.count() > 0 {
                1
            } else {
                0
            };
            let prices = if case == "unknown" {
                Value::Null
            } else {
                json!({"prompt":"0","completion":price})
            };
            let mut rows = vec![
                json!({"id":LOCAL,"owned_by":"basalt","status":{"value":"loaded"}}),
                json!({"id":CLOUD,"pricing":prices}),
                json!({"id":SECOND,"pricing":prices}),
            ];
            if matches!(
                case,
                "gateway" | "gateway-stall" | "gateway-unchecked" | "gateway-repair"
            ) {
                let used = ep.count();
                return Json(json!({
                    "data":[rows[1]],
                    "hk":{"version":1,"epoch":"fca00000000000000000000000000000",
                        "next":used+1,"remaining":10-used,"concurrency":1,"window":4,
                        "rate_limit":30,"rate_remaining":29,"rate_next_ms":500,"rattle":case != "gateway-unchecked"}
                }))
                .into_response();
            }
            if case == "duplicate" {
                rows.push(rows[1].clone());
            }
            if case == "redirect" {
                return Redirect::temporary("/not-allowed").into_response();
            }
            json!({"data":rows})
        }
        "/v1/status" => json!({
            "service":"basalt","model":LOCAL,"loaded":case!="unloaded-pause",
            "paused":matches!(case,"paused"|"unloaded-pause"),
            "concurrency":{
                "serving":1,"queued":u64::from(case=="queued"),
                "running":u64::from(ep.busy.load(Ordering::SeqCst))
            },
            "activity":{"in_flight":u64::from(case=="in-flight")}
        }),
        "/v1/chat/completions" => {
            let req: Value = serde_json::from_slice(&body).unwrap();
            let i = {
                let mut seen = ep.posts.lock().unwrap();
                seen.push(req.clone());
                seen.len()
            };
            let cloud = req["model"] != LOCAL;
            assert_eq!(auth, cloud);
            if cloud {
                assert!([CLOUD, SECOND].contains(&req["model"].as_str().unwrap()));
                assert_eq!(
                    req["provider"],
                    json!({"allow_fallbacks":false,"max_price":{"request":0,"prompt":0,"completion":0}})
                );
                assert!(req.get("tools").is_none());
                assert!(req["max_tokens"].as_u64().is_some());
                assert_eq!(req["usage"]["include"], true);
            }
            if case == "throttle-repair" && matches!(i, 1 | 3) {
                return (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "1")], KEY)
                    .into_response();
            }
            if case == "throttle" && i == 1 {
                return (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "300")], KEY)
                    .into_response();
            }
            if case == "slow" || matches!(case, "stall" | "gateway-stall") && i == 1 {
                let n = ep.active.fetch_add(1, Ordering::SeqCst) + 1;
                ep.peak.fetch_max(n, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(if case == "slow" {
                    30
                } else {
                    6000
                }))
                .await;
                ep.active.fetch_sub(1, Ordering::SeqCst);
            }
            let model = if case == "mismatch" {
                "unexpected"
            } else {
                req["model"].as_str().unwrap()
            };
            let brief = req["messages"].as_array().unwrap().iter().find_map(|m| {
                serde_json::from_str::<hsk_types::ReviewBrief>(m["content"].as_str()?).ok()
            });
            let answer = match case {
                "integer" => "2".to_string(),
                "empty-proof" => "12345678".to_string(),
                "refuse-proof" => "No issues.".to_string(),
                "throttle-repair" if i == 2 => "DO_NOT_REPLAY".to_string(),
                "retry-proof" | "gateway-repair" if i == 1 => "DO_NOT_REPLAY".to_string(),
                "wrong-reference" if i == 1 => "2".to_string(),
                "wrong-reference" => "5".to_string(),
                "cannot-decide" => json!({"verdict":"UNKNOWN","summary":"No attempt count","missing":"The limit value for this operation"}).to_string(),
                _ if brief.as_ref().is_some_and(|b| !b.sources.is_empty()) => {
                    let brief = brief.unwrap();
                    let mut cites: Vec<_> = brief.sources.iter().map(|src| {
                        let (n,line) = src.source.lines().enumerate().find(|(_,l)|!l.trim().is_empty()).unwrap();
                        json!({"path":src.path,"line":n+1,"quote":line})
                    }).collect();
                    if case == "bad-cite" { cites[0]["line"] = json!(999); }
                    if case == "incomplete" { cites.pop(); }
                    let pad = if case == "long-review" { "Details. ".repeat(800) } else { String::new() };
                    json!({"verdict":if matches!(case, "finding" | "long-review") {"FAIL"} else {"PASS"},
                        "summary":format!("Checked the attempt limit. {pad}"),
                        "actual":format!("At equality another call is possible. {pad}"),
                        "expected":"Stop at the configured limit","verify":"Check used=3 and limit=3",
                        "evidence":cites}).to_string()
                }
                "conflict" if i == 2 => "ANOTHER answer".to_string(),
                "weak" => "WRONG answer".to_string(),
                "unicode" => format!("{} answer", "Résumé 🍊\n\"".repeat(900)),
                _ => "GOOD answer".to_string(),
            };
            let mut usage = json!({"prompt_tokens":17,"completion_tokens":3,"total_tokens":20});
            if case != "unpriced" {
                usage["cost"] = json!(if case == "charge" { 0.1 } else { 0.0 });
            }
            if case == "byok" {
                usage["is_byok"] = json!(true);
            }
            if case == "details" {
                usage["cost_details"] = json!({"upstream_inference_cost":0.001});
            }
            json!({"model":model,"usage":usage,"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":answer}}]})
        }
        _ => panic!("unexpected request {}", uri.path()),
    };
    if matches!(
        case,
        "gateway" | "gateway-stall" | "gateway-unchecked" | "gateway-repair"
    ) {
        return (
            [
                ("x-hk-stage", "settled"),
                ("x-hk-ticket", headers["x-hk-ticket"].to_str().unwrap()),
            ],
            Json(response),
        )
            .into_response();
    }
    Json(response).into_response()
}

fn task(root: &Path, id: &str, public: bool) -> Value {
    let mut item = json!({"id":id,"workdir":root,"prompt":format!("review {id}"),"metadata":{},
        "policy":{"name":"test","system_prompt":"Return a verdict."},
        "limits":{"max_turns":3,"wall_clock_secs":10},
        "route":{"model":"ignored","base_url":"http://unused.invalid","api_key_env":"NOT_USED"},
        "result_file":"answer.md","accept":[{"type":"must_match","pattern":"answer$","path":"answer.md"}]});
    if public {
        item["metadata"]["hk.privacy"] = json!("shareable");
    }
    item
}

fn plan(root: &Path, providers: &[Value], tasks: &[Value]) {
    fs::create_dir_all(root.join("plan")).unwrap();
    fs::write(
        root.join("plan/pool.json"),
        json!({"concurrency":4,"providers":providers}).to_string(),
    )
    .unwrap();
    fs::write(
        root.join("plan/tasks.jsonl"),
        tasks
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
}

fn cmd(root: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_hk"));
    c.current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("ROUTER_TOKEN", KEY)
        .env("TOKIO_WORKER_THREADS", "2")
        .args(args);
    c
}

fn output(o: Output, code: i32) -> String {
    assert_eq!(o.status.code(), Some(code), "{o:?}");
    let s = String::from_utf8(o.stdout).unwrap();
    assert!(!s.contains(KEY) && !String::from_utf8_lossy(&o.stderr).contains(KEY));
    s
}

fn call(root: &Path, args: &[&str], code: i32) -> String {
    output(cmd(root, args).output().unwrap(), code)
}

fn run(root: &Path, args: &[&str], code: i32) -> Value {
    serde_json::from_str(&call(root, args, code)).unwrap()
}

fn load(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixed_project_keeps_private_branches_local_and_outputs_isolated() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let cpu = server("ok").await;
    let cloud = server("ok").await;
    let mut child = task(root, "child", true);
    child["depends_on"] = json!(["private"]);
    let mut leaf = task(root, "file-reader", true);
    leaf["tools"] = json!(["read_file"]);
    leaf["result_file"] = Value::Null;
    leaf["accept"] = json!([]);
    let mut strict = task(root, "local-route", true);
    strict["metadata"]["hk.capability"] = json!("local-only");
    plan(
        root,
        &[cloud.provider(true), cpu.provider(false)],
        &[
            child,
            task(root, "public", true),
            task(root, "private", false),
            leaf,
            strict,
        ],
    );
    let preview = run(
        root,
        &[
            "free-swarm",
            "run",
            "plan",
            "--allow-cloud",
            "--check",
            "--json",
        ],
        0,
    );
    assert_eq!(preview["tasks"][0]["private"], true);
    assert_eq!(preview["tasks"][0]["eligible"], json!(["local"]));
    assert_eq!(preview["tasks"][1]["eligible"], json!(["cloud", "local"]));
    assert_eq!(
        cloud.gets.load(Ordering::SeqCst) + cpu.gets.load(Ordering::SeqCst),
        0
    );
    assert!(!root.join("out").exists());
    let result = run(root, CLOUD_RUN, 0);
    assert_eq!(result["counts"]["done"], 5);
    assert_eq!(result["reported_cloud_cost_usd"], 0);
    assert_eq!(result["providers"][0]["verified_zero"], 1);
    assert_eq!(result["counts"]["unchecked"], 1);
    assert_eq!(result["phase"], "awaiting review");
    assert_eq!(cloud.count(), 1);
    let sent = cloud.calls()[0].to_string();
    assert!(sent.contains("review public"));
    assert!(
        !sent.contains("private") && !sent.contains("file-reader") && !sent.contains("GOOD answer")
    );
    assert_eq!(cpu.count(), 4);
    let prompts = cpu
        .calls()
        .into_iter()
        .map(|r| r.to_string())
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(prompts.matches("GOOD answer").count(), 1);
    assert!(!root.join("answer.md").exists());
    assert_eq!(run(root, STATUS, 0), result);
    assert_eq!(run(root, RESUME, 0), result);
    assert_eq!((cpu.count(), cloud.count()), (4, 1));
    let report = run(root, REVIEW, 0);
    assert!(
        report["exceptions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["id"] == "file-reader" && e["check_scope"] == "unchecked")
    );
    assert!(!report.to_string().contains("GOOD answer"));
    assert!(
        !fs::read_to_string(root.join("out/swarm.json"))
            .unwrap()
            .contains("NOT_USED")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requires_both_shareable_inputs_and_opt_in_and_rejects_untrusted_routes() {
    let ep = server("ok").await;
    for (args, public) in [(RUN, true), (CLOUD_RUN, false)] {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        plan(root, &[ep.provider(true)], &[task(root, "task", public)]);
        assert_eq!(run(root, args, 2)["counts"]["blocked"], 1);
    }
    for id in [
        "tier2-free-cloud",
        "openrouter/free",
        "opencode-zen/paid",
        "groq/x",
        "openrouter/openrouter/auto:free",
        "openrouter/a/b:free:online",
        "../bad:free",
    ] {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let mut provider = ep.provider(true);
        provider["models"][0]["id"] = json!(id);
        plan(root, &[provider], &[task(root, "task", true)]);
        call(root, CLOUD_RUN, 1);
        assert!(!root.join("out").exists());
    }
    for url in [
        "http://example.invalid/v1",
        "http://user@127.0.0.1/v1",
        "http://127.0.0.1/v1?target=test",
    ] {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let mut provider = ep.provider(true);
        provider["base_url"] = json!(url);
        plan(root, &[provider], &[task(root, "task", true)]);
        call(root, CLOUD_RUN, 1);
    }
    assert_eq!(ep.count() + ep.gets.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refuses_bad_pricing_or_redirect_before_any_prompt_and_checks_again_before_second() {
    for case in ["paid", "unknown", "duplicate", "redirect", "price-change"] {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let ep = server(case).await;
        plan(
            root,
            &[ep.provider(true)],
            &[task(root, "a", true), task(root, "b", true)],
        );
        let state = run(root, CLOUD_RUN, 2);
        let expected = usize::from(case == "price-change");
        assert_eq!(ep.count(), expected);
        assert_eq!(state["counts"]["done"], expected);
        assert_eq!(state["providers"][0]["state"], "on hold");
        assert_eq!(ep.gets.load(Ordering::SeqCst), expected + 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn suspicious_charge_unknown_cost_or_mismatched_identity_suspends_future_work() {
    for case in ["charge", "unpriced", "mismatch", "byok", "details"] {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let ep = server(case).await;
        let mut p = ep.provider(true);
        p["slots"] = json!(4);
        plan(root, &[p], &[task(root, "a", true), task(root, "b", true)]);
        let result = run(root, CLOUD_RUN, 1);
        assert_eq!(result["providers"][0]["state"], "suspended");
        assert!(result["reported_cloud_cost_usd"].is_null());
        assert_eq!(result["providers"][0]["verified_zero"], 0);
        assert_eq!(result["counts"]["failed"], 1);
        assert_eq!(result["counts"]["queued"], 1);
        assert_eq!(run(root, RESUME, 1)["counts"]["failed"], 1);
        assert!(run(root, REVIEW, 0)["digest"].is_null());
        assert_eq!(ep.count(), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn throttle_cools_all_models_and_never_retries_below_the_scheduler() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let ep = server("throttle").await;
    let mut p = ep.provider(true);
    p["models"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":SECOND,"capabilities":["review"]}));
    plan(root, &[p], &[task(root, "a", true), task(root, "b", true)]);
    let s = run(root, CLOUD_RUN, 2);
    assert_eq!(s["providers"][0]["calls"], 1);
    assert_eq!(s["providers"][0]["remaining"], 9);
    assert_eq!(s["providers"][0]["state"], "rate limited");
    assert_eq!(s["counts"]["queued"], 2);
    assert_eq!(s, run(root, RESUME, 2));
    assert_eq!(ep.count(), 1);
    assert_eq!(ep.gets.load(Ordering::SeqCst), 1);
    let path = root.join("out/attempts/a/1/tasks/a/result.json");
    assert_eq!(load(&path)["error"]["retry_after_ms"], 300000);
    assert!(!fs::read_to_string(path).unwrap().contains(KEY));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn project_waits_for_reset_and_reuses_receipts_across_resume() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let ep = server("ok").await;
    let mut p = ep.provider(true);
    p["quota"] = json!({"requests":1,"window_secs":1});
    p["models"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":SECOND,"capabilities":["review"]}));
    plan(root, &[p], &[task(root, "a", true), task(root, "b", true)]);
    let s = run(root, CLOUD_RUN, 2);
    assert_eq!(s["providers"][0]["remaining"], 0);
    assert_eq!(s["counts"]["done"], 1);
    // A resume never reads a subsequently edited draft.
    fs::remove_dir_all(root.join("plan")).unwrap();
    let s = run(root, &["swarm", "resume", "out", "--wait", "--json"], 0);
    assert_eq!(s["counts"]["done"], 2);
    assert_eq!(s["providers"][0]["calls"], 2);
    assert_eq!(s["providers"][0]["tokens"], 40);
    assert_eq!(ep.count(), 2);
    assert_eq!(ep.calls()[0]["model"], CLOUD);
    assert_eq!(ep.calls()[1]["model"], SECOND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn higher_remaining_budget_wins_and_requests_are_reserved_before_parallel_dispatch() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let first = server("ok").await;
    let second = server("slow").await;
    let mut a = first.provider(true);
    a["name"] = json!("small");
    a["quota"] = json!({"requests":10,"remaining":1,"window_secs":300});
    let mut b = second.provider(true);
    b["slots"] = json!(4);
    b["quota"] = json!({"requests":2,"window_secs":300});
    let tasks: Vec<_> = (0..8)
        .map(|n| task(root, &format!("job-{n}"), true))
        .collect();
    plan(root, &[a, b], &tasks);
    let s = run(root, CLOUD_RUN, 2);
    assert_eq!(s["tasks"][0]["provider"], "cloud");
    assert_eq!(s["counts"]["done"], 3);
    assert_eq!(s["counts"]["queued"], 5);
    assert_eq!((first.count(), second.count()), (1, 2));
    assert!(second.peak.load(Ordering::SeqCst) <= 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_basalt_does_not_disclose_private_work_and_real_capacity_wins() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let local = server("slow").await;
    let cloud = server("ok").await;
    local.busy.store(true, Ordering::SeqCst);
    let tasks: Vec<_> = (0..6)
        .map(|i| task(root, &format!("private-{i}"), false))
        .collect();
    plan(root, &[cloud.provider(true), local.provider(false)], &tasks);
    let s = run(root, CLOUD_RUN, 2);
    assert_eq!(s["counts"]["queued"], 6);
    assert_eq!(s["providers"][1]["note"], "Basalt busy");
    assert_eq!(local.count(), 0);
    local.busy.store(false, Ordering::SeqCst);
    assert_eq!(run(root, RESUME, 0)["counts"]["done"], 6);
    assert_eq!(cloud.count() + cloud.gets.load(Ordering::SeqCst), 0);
    assert_eq!(local.peak.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_basalt_includes_queued_work_and_requests_before_generation() {
    for case in ["in-flight", "queued"] {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let local = server(case).await;
        plan(
            root,
            &[local.provider(false)],
            &[task(root, "private", false)],
        );
        let probe = run(
            root,
            &["swarm", "run", "plan", "--check", "--probe", "--json"],
            2,
        );
        assert_eq!(probe["checks"][0]["state"], "busy");
        let result = run(root, RUN, 2);
        assert_eq!(result["providers"][0]["note"], "Basalt busy");
        assert_eq!(result["counts"]["queued"], 1);
        assert_eq!(local.count(), 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agreement_on_an_integer_is_not_an_independent_answer_check() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let ep = server("integer").await;
    let mut tasks = [task(root, "one", false), task(root, "two", false)];
    for t in &mut tasks {
        t["metadata"]["hk.consensus"] = json!("answer");
        t["prompt"] = json!("Give two plus three in digits");
        t["accept"][0]["pattern"] = json!("^[0-9]+$");
    }
    scored_plan(root, &[ep.provider(false)], &tasks);
    let status = run(root, RUN, 0);
    assert_eq!(status["evaluation"][0]["passed"], 2);
    assert_eq!(status["evaluation"][0]["rank_checks"], 0);
    let summary = run(root, REVIEW, 0);
    assert_eq!(summary["exception_count"], 2);
    assert_eq!(summary["disagreements"], json!({}));
    assert_eq!(summary["exceptions"][0]["check_scope"], "pattern");
    assert_eq!(summary["exceptions"][0]["issue"], "pattern checks only");
    assert_eq!(ep.count(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parent_must_resolve_disagreements_and_approve_the_exact_set_once() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let ep = server("conflict").await;
    let mut tasks = [task(root, "one", false), task(root, "two", false)];
    for t in &mut tasks {
        t["metadata"]["hk.consensus"] = json!("design");
    }
    plan(root, &[ep.provider(false)], &tasks);
    assert_eq!(run(root, RUN, 0)["counts"]["review"], 2);
    let summary = run(root, REVIEW, 0);
    assert_eq!(summary["disagreements"]["design"], json!(["one", "two"]));
    assert_eq!(summary, run(root, REVIEW, 0));
    let digest = summary["digest"].as_str().unwrap();
    let mut approve = vec![
        "swarm",
        "approve",
        "out",
        "--reviewer",
        "parent",
        "--digest",
        "stale",
        "--pick",
        "design=two",
    ];
    call(root, &approve, 1);
    approve[6] = digest;
    call(root, &approve[..7], 1);
    approve[8] = "design=other";
    call(root, &approve, 1);
    approve[8] = "design=two";
    let decision = run(root, &approve, 0);
    assert_eq!(decision["picks"]["design"], "two");
    assert_eq!(run(root, REVIEW, 0)["decision"], decision);
    assert_eq!(run(root, STATUS, 0)["phase"], "approved");
    call(root, &approve, 1);
    call(root, RESUME, 1);
    assert_eq!(ep.count(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn corrupted_results_and_plans_never_reach_review_or_resume() {
    let ep = server("ok").await;
    for name in [
        "swarm.json",
        "attempts/a/1/tasks/a/receipt.json",
        "attempts/a/1/tasks/a/result.json",
        "attempts/a/1/tasks/a/spec.json",
        "attempts/a/1/output/answer.md",
    ] {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        plan(root, &[ep.provider(false)], &[task(root, "a", false)]);
        run(root, RUN, 0);
        let path = root.join("out").join(name);
        if name == "swarm.json" {
            let mut item = load(&path);
            item["cloud"] = json!(true);
            fs::write(path, item.to_string()).unwrap();
        } else {
            fs::write(path, "{}").unwrap();
        }
        call(root, REVIEW, 1);
        call(root, RESUME, 1);
    }
    assert_eq!(ep.count(), 5);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_replay_when_process_dies_between_receipt_and_journal_update() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let ep = server("ok").await;
    plan(root, &[ep.provider(false)], &[task(root, "a", false)]);
    run(root, RUN, 0);
    let journal = root.join("out/swarm.jsonl");
    let mut bytes = fs::read(&journal).unwrap();
    bytes.truncate(bytes.len() - 11);
    fs::write(journal, bytes).unwrap();
    assert_eq!(run(root, STATUS, 0)["counts"]["interrupted"], 1);
    assert_eq!(run(root, RESUME, 0)["counts"]["done"], 1);
    assert_eq!(ep.count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigkill_retains_quota_and_requires_explicit_retry_after_lock_release() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let ep = server("stall").await;
    plan(root, &[ep.provider(true)], &[task(root, "a", true)]);
    let mut driver = cmd(root, CLOUD_RUN).spawn().unwrap();
    let start = Instant::now();
    while ep.count() == 0 && start.elapsed() < Duration::from_secs(4) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(ep.count(), 1);
    assert_eq!(run(root, STATUS, 0)["counts"]["running"], 1);
    call(root, RESUME, 1);
    driver.kill().unwrap();
    driver.wait().unwrap();
    let result = run(root, RESUME, 2);
    assert_eq!(result["counts"]["interrupted"], 1);
    assert_eq!(result["providers"][0]["remaining"], 9);
    let history = fs::read(root.join("out/swarm.jsonl")).unwrap();
    assert_eq!(run(root, RESUME, 2), result);
    assert_eq!(fs::read(root.join("out/swarm.jsonl")).unwrap(), history);
    assert_eq!(ep.count(), 1);
    let s = run(
        root,
        &["swarm", "resume", "out", "--retry-interrupted", "--json"],
        0,
    );
    assert_eq!(s["providers"][0]["remaining"], 8);
    assert_eq!(s["tasks"][0]["attempt"], 2);
    assert_eq!(s["providers"][0]["cloud_attempts"], 2);
    assert_eq!(s["providers"][0]["verified_zero"], 1);
    assert!(s["reported_cloud_cost_usd"].is_null());
    assert_eq!(ep.count(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cooperating_projects_share_one_basalt_slot() {
    use std::process::Stdio;
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let ep = server("slow").await;
    plan(
        root,
        &[ep.provider(false)],
        &[task(root, "a", false), task(root, "b", false)],
    );
    let launch = |dir| {
        cmd(
            root,
            &["swarm", "run", "plan", "--out", dir, "--wait", "--json"],
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
    };
    let a = launch("one");
    let b = launch("two");
    for child in [a, b] {
        let s: Value = serde_json::from_str(&output(child.wait_with_output().unwrap(), 0)).unwrap();
        assert_eq!(s["counts"]["done"], 2);
    }
    assert_eq!(ep.count(), 4);
    assert_eq!(ep.peak.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_during_a_long_reset_wait_is_prompt_and_recoverable() {
    use nix::{
        sys::signal::{Signal, kill},
        unistd::Pid,
    };
    use std::process::Stdio;
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let ep = server("ok").await;
    let mut p = ep.provider(true);
    p["quota"]["remaining"] = json!(0);
    plan(root, &[p], &[task(root, "a", true)]);
    let child = cmd(root, &[CLOUD_RUN, &["--wait"]].concat())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        if fs::read_to_string(root.join("out/swarm.jsonl")).is_ok_and(|s| s.contains("exhausted")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    kill(Pid::from_raw(child.id() as i32), Signal::SIGINT).unwrap();
    output(child.wait_with_output().unwrap(), 130);
    assert_eq!(run(root, RESUME, 2)["counts"]["queued"], 1);
    assert_eq!(ep.count() + ep.gets.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probing_reports_metadata_without_prompts_writes_or_unneeded_connections() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let local = server("ok").await;
    let cloud = server("unknown").await;
    let mut public = task(root, "public", true);
    public["metadata"]["hk.capability"] = json!("cloud-only");
    let private = task(root, "private", false);
    plan(
        root,
        &[local.provider(false), cloud.provider(true)],
        &[private, public],
    );
    let probe = ["swarm", "run", "plan", "--check", "--probe", "--json"];
    let s = run(root, &probe, 2);
    assert_eq!(s["offline"], false);
    assert_eq!(s["checks"][0]["models"], json!([LOCAL]));
    assert_eq!(s["checks"][0]["serving"], 1);
    assert_eq!(s["tasks"][0]["ready"], json!(["local"]));
    assert_eq!(s["checks"][1]["state"], "unused");
    assert_eq!(cloud.gets.load(Ordering::SeqCst), 0);
    let s = run(root, &[&probe[..], &["--allow-cloud"]].concat(), 2);
    assert_eq!(s["tasks"][1]["cloud_eligible"], true);
    assert_eq!(s["tasks"][1]["ready"], json!([]));
    assert_eq!(s["blocked"], 1);
    assert_eq!(s["max_requests_first_pass"], 2);
    assert_eq!(cloud.gets.load(Ordering::SeqCst), 1);
    assert_eq!(local.count() + cloud.count(), 0);
    assert!(!s.to_string().contains("review private"));
    assert!(!root.join(".local").exists() && !root.join("out").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_token_window_reserves_limits_reconciles_actuals_and_reports_shortfalls() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let ep = server("ok").await;
    let mut p = ep.provider(true);
    p["quota"]["tokens"] = json!(220);
    let mut tasks: Vec<_> = (0..4)
        .map(|i| task(root, &format!("job-{i}"), true))
        .collect();
    for t in &mut tasks[..3] {
        t["limits"]["token_budget"] = json!(200);
    }
    plan(root, &[p], &tasks);
    let s = run(root, CLOUD_RUN, 2);
    assert_eq!(s["counts"]["done"], 2);
    assert_eq!(s["counts"]["queued"], 1);
    assert_eq!(s["counts"]["blocked"], 1);
    let b = &s["providers"][0];
    assert_eq!(b["remaining"], 8);
    assert_eq!(b["tokens_remaining"], 180);
    assert_eq!(b["state"], "exhausted");
    assert_eq!(b["reset_at_ms"], b["retry_at_ms"]);
    assert_eq!(ep.count(), 2);
    assert_eq!(run(root, RESUME, 2)["counts"]["queued"], 1);
    assert_eq!(ep.count(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_checks_block_descendants_and_parent_can_read_bounded_pages_or_one_answer() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let ep = server("ok").await;
    let mut reject = task(root, "rejected", false);
    reject["accept"][0]["pattern"] = json!("no match");
    let mut child = task(root, "blocked", true);
    child["depends_on"] = json!(["rejected"]);
    let mut tasks = vec![reject, child];
    for id in ["unchecked-a", "unchecked-b"] {
        let mut t = task(root, id, false);
        t["accept"] = json!([]);
        tasks.push(t);
    }
    plan(root, &[ep.provider(false)], &tasks);
    let s = run(root, RUN, 1);
    assert_eq!(s["counts"]["blocked"], 1);
    assert_eq!(s["counts"]["rejected"], 1);
    let page = |offset| {
        run(
            root,
            &[REVIEW, &["--offset", offset, "--limit", "2"]].concat(),
            0,
        )
    };
    let a = page("0");
    assert!(a["digest"].is_null());
    assert_eq!(a["exception_count"], 3);
    assert_eq!(a["next_offset"], 2);
    assert_eq!(a["exceptions"].as_array().unwrap().len(), 2);
    assert!(!a.to_string().contains("GOOD answer"));
    let b = page("2");
    assert_eq!(b["exceptions"][0]["id"], "unchecked-b");
    assert!(b["next_offset"].is_null());
    for id in ["blocked", "absent", "../attempts"] {
        call(root, &[REVIEW, &["--task", id]].concat(), 1);
    }
    let answer = run(root, &[REVIEW, &["--task", "rejected"]].concat(), 0);
    assert_eq!(answer["untrusted_answer"], "GOOD answer");
    assert_eq!(answer["state"], "rejected");
    assert_eq!(answer["private"], true);
    assert!(!answer.to_string().contains("review rejected"));
    assert_eq!(ep.count(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_plans_and_unconfined_outputs_are_refused_before_probing() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let ep = server("ok").await;
    for case in ["judge", "write", "outside", "cycle", "policy"] {
        let mut a = task(root, "a", true);
        let mut b = task(root, "b", false);
        match case {
            "judge" => {
                a["accept"] = json!([{"type":"judge","criteria":"anything","inputs":["answer.md"],"route":{"base_url":ep.url,"model":CLOUD}}])
            }
            "write" => a["tools"] = json!(["write_file"]),
            "outside" => a["accept"][0]["path"] = json!("other.md"),
            "cycle" => {
                a["depends_on"] = json!(["b"]);
                b["depends_on"] = json!(["a"]);
            }
            _ => a["metadata"]["hk.privacy"] = json!("yes"),
        }
        plan(root, &[ep.provider(true)], &[a, b]);
        call(root, CLOUD_RUN, 1);
        assert!(!root.join("out").exists());
    }
    assert_eq!(ep.count() + ep.gets.load(Ordering::SeqCst), 0);
}

#[test]
fn init_snapshots_only_selected_files_inside_the_project_and_hides_their_contents() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let project = root.join("project dir");
    fs::create_dir(&project).unwrap();
    fs::write(project.join("select.rs"), "opaque project fixture").unwrap();
    fs::write(project.join("too_big"), "a".repeat(65537)).unwrap();
    fs::write(root.join("elsewhere"), "NEVER").unwrap();
    symlink(root.join("elsewhere"), project.join("symlink")).unwrap();
    let args = [
        "swarm",
        "init",
        "plan",
        "--project",
        "project dir",
        "--file",
    ];
    for name in ["../elsewhere", "symlink", "too_big"] {
        call(root, &[&args[..], &[name]].concat(), 1);
        assert!(!root.join("plan").exists());
    }
    call(root, &[&args[..], &["select.rs"]].concat(), 0);
    assert_eq!(
        fs::metadata(root.join("plan"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let snapshot = fs::read_to_string(root.join("plan/tasks.jsonl")).unwrap();
    assert!(snapshot.contains("opaque project fixture") && !snapshot.contains("NEVER"));
    fs::write(project.join("select.rs"), "edited").unwrap();
    let s = run(root, &["swarm", "run", "plan", "--check", "--json"], 0);
    assert_eq!(s["tasks"][0]["private"], true);
    assert_eq!(s["tasks"][0]["id"], "review-001");
    assert!(!s.to_string().contains("opaque project fixture"));
    assert_eq!(
        fs::read_to_string(root.join("plan/tasks.jsonl")).unwrap(),
        snapshot
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_init_needs_no_other_route_and_only_uses_the_client_key() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let gateway = server("gateway").await;
    let port = reqwest::Url::parse(&gateway.url)
        .unwrap()
        .port()
        .unwrap()
        .to_string();
    call(
        root,
        &[
            "swarm",
            "init",
            "plan",
            "--gateway-model",
            "studio/model:free",
            "--gateway-port",
            &port,
            "--require-rattle",
            "--requests",
            "3",
            "--window-secs",
            "120",
        ],
        0,
    );
    let pool = load(&root.join("plan/pool.json"));
    assert_eq!(pool["providers"].as_array().unwrap().len(), 1);
    let route = &pool["providers"][0];
    assert_eq!(route["kind"], "gateway");
    assert_eq!(route["api_key_env"], "RR_CLIENT_KEY");
    assert_eq!(route["models"][0]["id"], CLOUD);
    assert_eq!(route["base_url"], gateway.url);
    assert_eq!(route["require_rattle"], true);
    assert_eq!(route["quota"]["window_secs"], 120);
    assert!(!pool.to_string().contains(KEY));
    let denied = cmd(
        root,
        &["swarm", "run", "plan", "--check", "--probe", "--json"],
    )
    .env("RR_CLIENT_KEY", KEY)
    .output()
    .unwrap();
    let denied: Value = serde_json::from_str(&output(denied, 2)).unwrap();
    assert_eq!(denied["blocked"], 1);
    let probe = [
        "swarm",
        "run",
        "plan",
        "--check",
        "--probe",
        "--allow-cloud",
        "--json",
    ];
    let no_key = run(root, &probe, 2);
    assert_eq!(no_key["blocked"], 1);
    assert_eq!(gateway.gets.load(Ordering::SeqCst), 0);
    let execute = |args| {
        let out = cmd(root, args)
            .env_remove("ROUTER_TOKEN")
            .env("RR_CLIENT_KEY", KEY)
            .output()
            .unwrap();
        serde_json::from_str::<Value>(&output(out, 0)).unwrap()
    };
    let ready = execute(&probe);
    assert_eq!(ready["tasks"][0]["ready"], json!(["rr"]));
    assert_eq!(gateway.count(), 0);
    let result = execute(CLOUD_RUN);
    assert_eq!(result["counts"]["done"], 1);
    assert_eq!(result["providers"][0]["verified_zero"], 1);
    assert_eq!(result["providers"][0]["remaining"], 2);
    assert_eq!(gateway.count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_init_keeps_private_files_on_explicit_local_routes() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("private"), "private only").unwrap();
    fs::write(root.join("public"), "shareable").unwrap();
    let args = [
        "swarm",
        "init",
        "plan",
        "--gateway-model",
        "studio/model:free",
        "--requests",
        "2",
        "--separate",
        "--file",
        "private",
        "--share-file",
        "public",
    ];
    call(root, &args, 1);
    assert!(!root.join("plan").exists());
    call(root, &[&args[..], &["--with-basalt"]].concat(), 0);
    let check = run(
        root,
        &["swarm", "run", "plan", "--allow-cloud", "--check", "--json"],
        0,
    );
    assert_eq!(check["tasks"][0]["eligible"], json!(["basalt"]));
    assert_eq!(check["tasks"][1]["eligible"], json!(["basalt", "rr"]));
    assert_eq!(
        check["pool"]["providers"][1]["base_url"],
        "http://127.0.0.1:20138/v1"
    );
    assert!(!check.to_string().contains("private only"));

    let local = server("ok").await;
    let gateway = server("gateway-unchecked").await;
    let mut pool = check["pool"].clone();
    pool["providers"][0]["base_url"] = json!(local.url);
    pool["providers"][1]["base_url"] = json!(gateway.url);
    let execute = |pool: &Value, dir: &str| {
        fs::write(root.join("plan/pool.json"), pool.to_string()).unwrap();
        let out = cmd(
            root,
            &[
                "swarm",
                "run",
                "plan",
                "--out",
                dir,
                "--allow-cloud",
                "--json",
            ],
        )
        .env("RR_CLIENT_KEY", KEY)
        .output()
        .unwrap();
        let report: Value = serde_json::from_str(&output(out, 0)).unwrap();
        assert_eq!(report["counts"]["done"], 2);
    };
    pool["providers"][1]["require_rattle"] = json!(true);
    execute(&pool, "strict");
    assert_eq!(local.count(), 2);
    assert_eq!(gateway.count(), 0);

    pool["providers"][1]["require_rattle"] = json!(false);
    execute(&pool, "mixed");
    assert_eq!(gateway.count(), 1);
    let sent = gateway.calls()[0].to_string();
    assert!(!sent.contains("private only") && sent.contains("shareable"));
}

#[test]
fn gateway_init_rejects_incomplete_or_ambiguous_configuration_before_writing() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let both = ["--gateway-model", "studio/model:free", "--requests", "3"];
    for args in [
        vec!["--gateway-model", "studio/model:free"],
        vec!["--requests", "3"],
        vec!["--gateway-port", "20138"],
        vec!["--with-basalt"],
        vec!["--require-rattle"],
        vec!["--share-file", "private"],
        [&both[..], &["--router-model", CLOUD]].concat(),
        [&both[..], &["--gateway-port", "0"]].concat(),
    ] {
        call(root, &[&["swarm", "init", "plan"][..], &args].concat(), 2);
        assert!(!root.join("plan").exists());
    }
    for invalid in [
        "studio/paid",
        "opencode-zen/x-free",
        CLOUD,
        "OPENROUTER/x:free",
        "_vendor/m:free",
        "vendor/_m:free",
    ] {
        call(
            root,
            &[
                "swarm",
                "init",
                "plan",
                "--gateway-model",
                invalid,
                "--requests",
                "1",
            ],
            1,
        );
        assert!(!root.join("plan").exists());
    }
    call(
        root,
        &[
            &[
                "swarm",
                "init",
                "plan",
                "--with-basalt",
                "--gateway-port",
                "9292",
            ][..],
            &both,
        ]
        .concat(),
        1,
    );
    assert!(!root.join("plan").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixed_init_is_explicit_and_both_routes_work_with_the_generated_plan() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("internal.txt"), "never export").unwrap();
    fs::write(root.join("public.txt"), "share this").unwrap();
    fs::hard_link(root.join("internal.txt"), root.join("duplicate")).unwrap();
    let args = [
        "swarm",
        "init",
        "plan",
        "--separate",
        "--file",
        "internal.txt",
        "--router-model",
        CLOUD,
        "--router-model",
        SECOND,
        "--requests",
        "3",
        "--window-secs",
        "60",
        "--share-file",
    ];
    call(root, &[&args[..], &["duplicate"]].concat(), 1);
    assert!(!root.join("plan").exists());
    call(root, &[&args[..], &["public.txt"]].concat(), 0);
    let offline = run(root, &["swarm", "run", "plan", "--check", "--json"], 0);
    assert_eq!(offline["tasks"][1]["eligible"], json!(["basalt"]));
    assert_eq!(offline["pool"]["providers"][1]["quota"]["requests"], 3);
    let mixed = run(
        root,
        &["swarm", "run", "plan", "--allow-cloud", "--check", "--json"],
        0,
    );
    assert_eq!(mixed["tasks"][0]["eligible"], json!(["basalt"]));
    assert_eq!(mixed["tasks"][1]["eligible"], json!(["basalt", "router"]));
    let local = server("ok").await;
    let cloud = server("ok").await;
    let mut pool = mixed["pool"].clone();
    pool["providers"][0]["base_url"] = json!(local.url);
    pool["providers"][1]["base_url"] = json!(cloud.url);
    pool["providers"][1]["api_key_env"] = json!("ROUTER_TOKEN");
    fs::write(root.join("plan/pool.json"), pool.to_string()).unwrap();
    let ready = run(
        root,
        &[
            "swarm",
            "run",
            "plan",
            "--allow-cloud",
            "--check",
            "--probe",
            "--json",
        ],
        0,
    );
    assert_eq!(ready["checks"][1]["models"], json!([CLOUD, SECOND]));
    assert_eq!(local.count() + cloud.count(), 0);
    let s = run(root, CLOUD_RUN, 0);
    assert_eq!(s["counts"]["done"], 2);
    assert_eq!(s["providers"][1]["remaining"], 2);
    let sent = cloud.calls()[0].to_string();
    assert!(!sent.contains("never export") && !sent.contains("internal.txt"));
    assert!(sent.contains("share this"));
    assert!(local.calls()[0].to_string().contains("never export"));
    let summary = run(root, REVIEW, 0);
    assert_eq!(summary["reported_cloud_cost_usd"], 0);
    assert!(summary["digest"].is_string());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tampering_with_quota_or_decision_invalidates_the_event_chain() {
    let ep = server("ok").await;
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    plan(root, &[ep.provider(true)], &[task(root, "one", true)]);
    run(root, CLOUD_RUN, 0);
    let digest = run(root, REVIEW, 0)["digest"].as_str().unwrap().to_owned();
    call(
        root,
        &[
            "swarm",
            "approve",
            "out",
            "--reviewer",
            "parent",
            "--digest",
            &digest,
        ],
        0,
    );
    let path = root.join("out/swarm.jsonl");
    let bytes = fs::read_to_string(&path).unwrap();
    for (before, after) in [(r#""used":1"#, r#""used":0"#), ("parent", "forged")] {
        let changed = bytes.replacen(before, after, 1);
        assert_ne!(bytes, changed);
        fs::write(&path, changed).unwrap();
        call(root, REVIEW, 1);
        call(root, STATUS, 1);
    }
    assert_eq!(ep.count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_after_a_prompt_is_sent_does_not_refund_or_replay_it() {
    use nix::{
        sys::signal::{Signal, kill},
        unistd::Pid,
    };
    use std::process::Stdio;
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let ep = server("stall").await;
    plan(root, &[ep.provider(true)], &[task(root, "a", true)]);
    let driver = cmd(root, CLOUD_RUN)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while ep.count() == 0 && start.elapsed() < Duration::from_secs(4) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(ep.count(), 1);
    kill(Pid::from_raw(driver.id() as i32), Signal::SIGINT).unwrap();
    output(driver.wait_with_output().unwrap(), 130);
    let result = run(root, RESUME, 2);
    assert_eq!(result["counts"]["interrupted"], 1);
    assert_eq!(result["providers"][0]["remaining"], 9);
    assert_eq!(result["providers"][0]["cloud_attempts"], 1);
    assert!(result["reported_cloud_cost_usd"].is_null());
    assert_eq!(ep.count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn private_ancestry_survives_reverse_order_and_order_only_edges() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let cloud = server("ok").await;
    let mut last = task(root, "last", true);
    last["depends_on"] = json!(["middle"]);
    let mut middle = task(root, "middle", true);
    middle["depends_on"] = json!(["secret"]);
    middle["context_from_deps"] = json!(false);
    plan(
        root,
        &[cloud.provider(true)],
        &[last, middle, task(root, "secret", false)],
    );
    let result = run(root, CLOUD_RUN, 2);
    assert_eq!(result["counts"]["blocked"], 3);
    for row in result["tasks"].as_array().unwrap() {
        assert_eq!(row["private"], true);
        assert_eq!(row["eligible"], json!([]));
    }
    assert_eq!(cloud.count() + cloud.gets.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dependency_answers_are_clipped_at_utf8_boundaries_with_one_shared_limit() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let local = server("unicode").await;
    let ids: Vec<_> = (0..8).map(|i| format!("source-{i}")).collect();
    let mut tasks: Vec<_> = ids.iter().map(|id| task(root, id, false)).collect();
    let mut last = task(root, "merge", false);
    last["depends_on"] = json!(ids);
    tasks.push(last);
    plan(root, &[local.provider(false)], &tasks);
    assert_eq!(run(root, RUN, 0)["counts"]["done"], 9);
    let requests = local.calls();
    let prompt = requests.last().unwrap()["messages"][1]["content"]
        .as_str()
        .unwrap();
    let text = prompt.lines().last().unwrap();
    assert!(text.len() <= 32_768);
    let evidence: Vec<Value> = serde_json::from_str(text).unwrap();
    assert_eq!(evidence.len(), ids.len());
    for (item, id) in evidence.iter().zip(ids) {
        assert_eq!(item["task"], id);
        assert_eq!(item["clipped"], true);
        assert!(item["answer"].as_str().unwrap().contains("Résumé 🍊"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_throttled_task_can_finish_on_another_eligible_provider() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let cloud = server("throttle").await;
    let local = server("ok").await;
    plan(
        root,
        &[cloud.provider(true), local.provider(false)],
        &[task(root, "a", true)],
    );
    let result = run(root, CLOUD_RUN, 0);
    assert_eq!(result["providers"][0]["state"], "rate limited");
    assert_eq!(result["providers"][0]["remaining"], 9);
    assert_eq!(result["tasks"][0]["attempt"], 2);
    assert_eq!(result["tasks"][0]["provider"], "local");
    assert_eq!(result["counts"]["done"], 1);
    assert!(result["reported_cloud_cost_usd"].is_null());
    assert_eq!((cloud.count(), local.count()), (1, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_proxy_entry_does_not_override_an_operator_pause() {
    for case in ["paused", "unloaded-pause"] {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let ep = server(case).await;
        plan(root, &[ep.provider(false)], &[task(root, "private", false)]);
        let r = run(root, RUN, 2);
        assert_eq!(r["providers"][0]["note"], "Basalt paused by operator");
        assert_eq!(ep.count(), 0);
    }
}

fn scored_plan(root: &Path, providers: &[Value], tasks: &[Value]) {
    plan(root, providers, tasks);
    fs::write(
        root.join("plan/pool.json"),
        json!({"concurrency":1,"quality_routing":true,"providers":providers}).to_string(),
    )
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checked_quality_is_per_capability_and_never_outranks_privacy_or_capacity() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let local = server("weak").await;
    let cloud = server("ok").await;
    let mut providers = [cloud.provider(true), local.provider(false)];
    for provider in &mut providers {
        provider["models"][0]["capabilities"] = json!(["extract", "review"]);
    }
    let mut tasks = vec![];
    for provider in ["cloud", "local"] {
        for i in 0..4 {
            let mut t = task(root, &format!("{provider}-{i}"), true);
            t["metadata"]["hk.eval_split"] = json!("calibration");
            t["metadata"]["hk.eval_provider"] = json!(provider);
            t["accept"][0]["pattern"] = json!("^GOOD");
            tasks.push(t);
        }
    }
    let mut other = task(root, "unseen", true);
    other["metadata"]["hk.capability"] = json!("extract");
    tasks.extend([
        task(root, "review", true),
        other,
        task(root, "private", false),
    ]);
    let mut child = task(root, "ancestor", true);
    child["depends_on"] = json!(["private"]);
    child["context_from_deps"] = json!(false);
    tasks.push(child);
    scored_plan(root, &providers, &tasks);
    let r = run(root, CLOUD_RUN, 1);
    assert_eq!(r["quality_routing"], true);
    assert_eq!(r["counts"]["rejected"], 4);
    let rows = r["tasks"].as_array().unwrap();
    let assigned = |id: &str| {
        rows.iter().find(|t| t["id"] == id).unwrap()["provider"]
            .as_str()
            .unwrap()
    };
    assert_eq!(assigned("review"), "cloud");
    assert_eq!(assigned("unseen"), "local");
    assert_eq!(assigned("private"), "local");
    assert_eq!(assigned("ancestor"), "local");
    let report = r["evaluation"].as_array().unwrap();
    let calibration = |provider: &str| {
        report
            .iter()
            .find(|m| m["provider"] == provider && m["split"] == "calibration")
            .unwrap()
    };
    assert_eq!(calibration("cloud")["passed"], 4);
    assert_eq!(calibration("cloud")["rank_checks"], 4);
    assert_eq!(calibration("cloud")["rank_passed"], 4);
    assert_eq!(calibration("local")["rejected"], 4);
    assert_eq!(calibration("cloud")["tokens_per_pass"], 20);
    assert_eq!(calibration("local")["tokens_per_pass"], Value::Null);
    assert_eq!(calibration("local")["p95_ms"], Value::Null);
    assert_eq!(run(root, STATUS, 0)["evaluation"], r["evaluation"]);
    assert_eq!(cloud.count(), 5);
    assert!(!json!(cloud.calls()).to_string().contains("review ancestor"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_out_scores_and_unchecked_answers_cannot_train_dispatch() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let local = server("ok").await;
    let cloud = server("ok").await;
    let mut tasks = vec![];
    for i in 0..8 {
        let mut t = task(root, &format!("probe-{i}"), true);
        t["metadata"]["hk.eval_provider"] = json!("cloud");
        t["metadata"]["hk.eval_split"] = json!(if i < 4 { "holdout" } else { "calibration" });
        if i >= 4 {
            t["accept"] = json!([]);
        }
        tasks.push(t);
    }
    tasks.push(task(root, "new-job", true));
    scored_plan(root, &[cloud.provider(true), local.provider(false)], &tasks);
    let r = run(root, CLOUD_RUN, 0);
    assert_eq!(r["tasks"][8]["provider"], "local");
    assert_eq!(cloud.count(), 8);
    assert_eq!(local.count(), 1);
    assert_eq!(r["counts"]["unchecked"], 4);
    assert_eq!(r["evaluation"][0]["checked"], 0);
    assert_eq!(r["evaluation"][1]["passed"], 4);
    assert_eq!(r["evaluation"][1]["rank_checks"], 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pinned_evaluation_cannot_override_eligibility_or_dispatch_to_a_legacy_server() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let gateway = server("ok").await;
    let mut p = gateway.provider(true);
    p["kind"] = json!("gateway");
    let mut private = task(root, "secret", false);
    private["metadata"]["hk.eval_provider"] = json!("cloud");
    private["metadata"]["hk.eval_split"] = json!("holdout");
    let mut huge = task(root, "huge", true);
    huge["policy"]["max_output_tokens"] = json!(4097);
    let mut public = task(root, "safe", true);
    public["metadata"]["hk.gateway_ticket"] = json!("injected");
    scored_plan(root, &[p], &[private, huge, public]);
    let r = run(root, CLOUD_RUN, 2);
    assert_eq!(r["counts"]["blocked"], 2);
    assert_eq!(r["counts"]["queued"], 1);
    assert_eq!(gateway.gets.load(Ordering::SeqCst), 1);
    assert_eq!(gateway.count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn incidental_artifact_checks_cannot_promote_a_route() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let local = server("ok").await;
    let cloud = server("weak").await;
    let mut tasks = vec![];
    for i in 0..4 {
        let mut t = task(root, &format!("probe-{i}"), true);
        t["metadata"]["hk.eval_provider"] = json!("cloud");
        t["metadata"]["hk.eval_split"] = json!("calibration");
        t["accept"] = json!([
            {"type":"file_exists","path":"answer.md"},
            {"type":"min_bytes","path":"answer.md","bytes":1},
            {"type":"must_not_match","path":"answer.md","pattern":"NEVER"}
        ]);
        tasks.push(t);
    }
    tasks.push(task(root, "new-job", true));
    scored_plan(root, &[cloud.provider(true), local.provider(false)], &tasks);
    let r = run(root, CLOUD_RUN, 0);
    assert_eq!(r["tasks"][4]["provider"], "local");
    assert_eq!(r["evaluation"][0]["passed"], 4);
    assert_eq!(r["evaluation"][0]["rank_checks"], 0);
    assert_eq!(cloud.count(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_gateway_receipt_holds_the_whole_lane_until_explicit_retry() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let ep = server("gateway-stall").await;
    let mut p = ep.provider(true);
    p["kind"] = json!("gateway");
    p["require_rattle"] = json!(true);
    plan(root, &[p], &[task(root, "a", true), task(root, "b", true)]);
    let mut driver = cmd(root, CLOUD_RUN).spawn().unwrap();
    let start = Instant::now();
    while ep.count() == 0 && start.elapsed() < Duration::from_secs(4) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(ep.count(), 1);
    driver.kill().unwrap();
    driver.wait().unwrap();
    for _ in 0..2 {
        let r = run(root, RESUME, 2);
        assert_eq!(r["counts"]["interrupted"], 1);
        assert_eq!(r["counts"]["queued"], 1);
        assert_eq!(r["providers"][0]["remaining"], 9);
        assert_eq!(
            r["providers"][0]["note"],
            "missing receipt, reconcile gateway ledger"
        );
        assert_eq!(ep.gets.load(Ordering::SeqCst), 1);
        assert_eq!(ep.count(), 1);
    }
    let r = run(
        root,
        &["swarm", "resume", "out", "--retry-interrupted", "--json"],
        0,
    );
    assert_eq!(r["counts"]["done"], 2);
    assert_eq!(r["providers"][0]["remaining"], 7);
    assert_eq!(r["providers"][0]["unverified"], 1);
    assert!(r["reported_cloud_cost_usd"].is_null());
    assert_eq!(ep.count(), 3);
}

fn review_plan(root: &Path, ep: &Endpoint) {
    fs::write(
        root.join("retry.py"),
        "def may_dispatch(used, limit):\n    return used <= limit",
    )
    .unwrap();
    fs::write(root.join("rule.md"), "At most three attempts.").unwrap();
    call(
        root,
        &[
            "swarm",
            "init",
            "plan",
            "--goal",
            "Does may_dispatch enforce the limit?",
            "--file",
            "retry.py",
            "--file",
            "rule.md",
        ],
        0,
    );
    let mut pool = load(&root.join("plan/pool.json"));
    pool["providers"][0]["base_url"] = json!(ep.url);
    fs::write(root.join("plan/pool.json"), pool.to_string()).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clipped_review_keeps_the_verdict_and_citations_buried_in_the_middle() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let ep = server("long-review").await;
    review_plan(root, &ep);
    let first = load(&root.join("plan/tasks.jsonl"));
    let mut final_task = task(root, "decision", false);
    final_task["depends_on"] = json!(["review-001"]);
    plan(root, &[ep.provider(false)], &[first, final_task]);
    let outcome = run(root, RUN, 0);
    assert_eq!(outcome["counts"]["findings"], 1);
    let calls = ep.calls();
    assert_eq!(calls.len(), 2);
    let body = calls[1]["messages"][1]["content"].as_str().unwrap();
    let wire = body.lines().last().unwrap();
    assert!(wire.len() <= 32_767);
    let items: Vec<Value> = serde_json::from_str(wire).unwrap();
    let source = &items[0];
    assert_eq!(source["checks"], "evidence");
    assert_eq!(source["verdict"], "FAIL");
    assert_eq!(source["clipped"], true);
    assert!(!source["answer"].as_str().unwrap().contains("rule.md"));
    let detail = &source["review_excerpt"];
    assert!(detail.to_string().len() <= 2048);
    assert_eq!(
        detail["evidence"][1],
        json!({"path":"rule.md","line":1,"quote":"At most three attempts."})
    );
    assert_eq!(detail["verify"], "Check used=3 and limit=3");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_decision_keeps_both_snapshots_on_the_most_private_route() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    fs::write(root.join("private"), "Local rule with a private value").unwrap();
    fs::write(root.join("public"), "Implementation to compare").unwrap();
    let args = [
        "swarm",
        "init",
        "plan",
        "--gateway-model",
        "studio/model:free",
        "--requests",
        "3",
        "--file",
        "private",
        "--share-file",
        "public",
        "--share-goal",
        "Check both inputs",
    ];
    call(root, &args, 1);
    call(root, &[&args[..], &["--with-basalt"]].concat(), 0);
    let offline = run(
        root,
        &[
            "swarm",
            "run",
            "plan",
            "--check",
            "--allow-cloud",
            "--repair-once",
            "--json",
        ],
        0,
    );
    assert_eq!(offline["max_requests_first_pass"], 1);
    assert_eq!(offline["max_repair_requests"], 1);
    assert_eq!(offline["tasks"][0]["eligible"], json!(["basalt"]));
    assert_eq!(offline["tasks"][0]["check_scope"], "evidence");
    assert_eq!(offline["tasks"][0]["source_count"], 2);
    assert!(!offline.to_string().contains("private value"));
    let local = server("ok").await;
    let gateway = server("gateway").await;
    let mut pool = offline["pool"].clone();
    pool["providers"][0]["base_url"] = json!(local.url);
    pool["providers"][1]["base_url"] = json!(gateway.url);
    fs::write(root.join("plan/pool.json"), pool.to_string()).unwrap();
    fs::write(root.join("private"), "changed after init").unwrap();
    let result = run(root, CLOUD_RUN, 0);
    assert_eq!(result["tasks"][0]["verdict"], "PASS");
    assert_eq!(result["tasks"][0]["accepted"], true);
    assert_eq!(local.count(), 1);
    assert_eq!(gateway.gets.load(Ordering::SeqCst) + gateway.count(), 0);
    let sent = local.calls()[0].to_string();
    for needle in [
        "Check both inputs",
        "private value",
        "Implementation to compare",
    ] {
        assert!(sent.contains(needle));
    }
    assert!(!sent.contains("changed after init"));
    assert_eq!(run(root, REVIEW, 0)["exception_count"], 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn malformed_missing_and_fabricated_citations_fail_closed_by_default() {
    for case in ["empty-proof", "refuse-proof", "bad-cite", "incomplete"] {
        let temp = tempdir().unwrap();
        let ep = server(case).await;
        review_plan(temp.path(), &ep);
        let result = run(temp.path(), RUN, 1);
        assert_eq!(result["counts"]["rejected"], 1, "{case}");
        assert_eq!(result["tasks"][0]["accepted"], false);
        assert!(result["tasks"][0]["verdict"].is_null());
        assert_eq!(result["evaluation"][0]["rank_checks"], 0);
        assert!(run(temp.path(), REVIEW, 0)["digest"].is_null());
        assert_eq!(ep.count(), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn findings_and_gaps_require_attention_and_never_trigger_rewrites() {
    for (case, verdict, accepted, count) in [
        ("finding", "FAIL", json!(true), "findings"),
        ("cannot-decide", "UNKNOWN", Value::Null, "unknown"),
    ] {
        let temp = tempdir().unwrap();
        let ep = server(case).await;
        let root = temp.path();
        review_plan(root, &ep);
        let status = run(root, &[RUN, &["--repair-once"]].concat(), 0);
        let sent = ep.calls();
        let instructions = sent[0]["messages"][0]["content"].as_str().unwrap();
        assert_eq!(instructions.matches(r#""path":"path of source"#).count(), 2);
        assert!(!instructions.contains("retry.py"));
        let user = &sent[0]["messages"][1];
        assert_eq!(user["role"], "user");
        let wire: Value = serde_json::from_str(user["content"].as_str().unwrap()).unwrap();
        assert_eq!(
            wire["sources"][0]["numbered"],
            "1|def may_dispatch(used, limit):\n2|    return used <= limit"
        );
        assert_eq!(status["counts"][count], 1);
        assert_eq!(status["counts"]["review"], 1);
        assert_eq!(
            status["evaluation"][0]["inconclusive"],
            u64::from(accepted.is_null())
        );
        assert_eq!(status["tasks"][0]["accepted"], accepted);
        assert_eq!(status["tasks"][0]["verdict"], verdict);
        assert!(
            !status
                .to_string()
                .contains("limit value for this operation")
        );
        let review = run(root, REVIEW, 0);
        assert_eq!(review["exceptions"][0]["verdict"], verdict);
        assert_eq!(review["exceptions"][0]["check_scope"], "evidence");
        let one = run(root, &[REVIEW, &["--task", "review-001"]].concat(), 0);
        assert_eq!(one["verdict"], verdict);
        assert_eq!(one["accepted"], accepted);
        assert!(one.get("untrusted_brief").is_none());
        fs::write(root.join("rule.md"), "Changed after init").unwrap();
        let full = run(
            root,
            &[REVIEW, &["--task", "review-001", "--with-brief"]].concat(),
            0,
        );
        let brief = &full["untrusted_brief"];
        assert_eq!(brief["goal"], "Does may_dispatch enforce the limit?");
        assert_eq!(
            brief["sources"][0],
            json!({"path":"retry.py","source":"def may_dispatch(used, limit):\n    return used <= limit"})
        );
        assert_eq!(brief["sources"][1]["source"], "At most three attempts.");
        let digest = review["digest"].as_str().unwrap();
        run(
            root,
            &[
                "swarm",
                "approve",
                "out",
                "--digest",
                digest,
                "--reviewer",
                "parent",
            ],
            0,
        );
        let approved = run(root, REVIEW, 0);
        assert_eq!(approved["exception_count"], 0);
        assert_eq!(approved["counts"][count], 1);
        assert_eq!(ep.count(), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn correction_is_bounded_and_does_not_replay_the_rejected_text() {
    for (case, exit) in [("retry-proof", 0), ("bad-cite", 1)] {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let ep = server(case).await;
        review_plan(root, &ep);
        let status = run(root, &[RUN, &["--repair-once"]].concat(), exit);
        assert_eq!(status["providers"][0]["calls"], 2);
        assert_eq!(status["tasks"][0]["attempt"], 2);
        let messages = ep.calls()[1]["messages"].clone();
        assert!(
            messages[0]["content"]
                .as_str()
                .unwrap()
                .contains("Correction requested")
        );
        assert!(!messages.to_string().contains("DO_NOT_REPLAY"));
        for i in [1, 2] {
            let path = root.join(format!(
                "out/attempts/review-001/{i}/tasks/review-001/receipt.json"
            ));
            assert_eq!(load(&path)["accepted"], i == 2 && exit == 0);
        }
        assert_eq!(run(root, RESUME, exit)["tasks"][0]["attempt"], 2);
        assert_eq!(ep.count(), 2);
    }
}

#[test]
fn line_labels_count_toward_the_wire_limit_and_skip_exact_tasks() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    // This would fit as raw text, including JSON escaping, but not with labels.
    let text = "x\n".repeat(15_000);
    fs::write(root.join("lines"), &text).unwrap();
    fs::write(root.join("reference"), "15000").unwrap();
    let args = [
        "swarm",
        "init",
        "plan",
        "--goal",
        "Count rows",
        "--file",
        "lines",
    ];
    let out = cmd(root, &args).output().unwrap();
    assert!(String::from_utf8_lossy(&out.stderr).contains("exceeds 120 KiB"));
    output(out, 1);
    assert!(!root.join("plan").exists());
    call(
        root,
        &[&args[..], &["--expect-file", "reference"]].concat(),
        0,
    );
    let task = load(&root.join("plan/tasks.jsonl"));
    let brief: Value = serde_json::from_str(task["prompt"].as_str().unwrap()).unwrap();
    assert_eq!(brief["sources"][0], json!({"path":"lines","source":text}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exact_references_stay_out_of_both_requests_and_all_summary_views() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let ep = server("wrong-reference").await;
    fs::write(root.join("private-key"), "  5\n").unwrap();
    fs::hard_link(root.join("private-key"), root.join("other")).unwrap();
    let init = [
        "swarm",
        "init",
        "plan",
        "--share-goal",
        "Compute two plus three in digits",
        "--expect-file",
        "private-key",
        "--router-model",
        CLOUD,
        "--requests",
        "2",
    ];
    call(root, &[&init[..], &["--share-file", "other"]].concat(), 1);
    assert!(!root.join("plan").exists());
    call(root, &init, 0);
    let mut pool = load(&root.join("plan/pool.json"));
    pool["providers"] = json!([ep.provider(true)]);
    fs::write(root.join("plan/pool.json"), pool.to_string()).unwrap();
    fs::write(root.join("private-key"), "different").unwrap();
    let result = run(root, &[CLOUD_RUN, &["--repair-once"]].concat(), 0);
    assert_eq!(result["tasks"][0]["check_scope"], "exact");
    assert_eq!(result["tasks"][0]["accepted"], true);
    assert_eq!(result["providers"][0]["verified_zero"], 2);
    assert_eq!(ep.count(), 2);
    for req in ep.calls() {
        let sent = req["messages"].to_string();
        for needle in ["private-key", "5", "different"] {
            assert!(!sent.contains(needle), "{sent}");
        }
    }
    call(root, &[REVIEW, &["--with-brief"]].concat(), 2);
    let full = run(
        root,
        &[REVIEW, &["--task", "review-001", "--with-brief"]].concat(),
        0,
    );
    assert_eq!(
        full["untrusted_brief"],
        json!({"goal": "Compute two plus three in digits", "sources":[]})
    );
    assert!(!full.to_string().contains("private-key"));
    assert!(!full.to_string().contains("expected"));
    for view in [result, run(root, REVIEW, 0), run(root, STATUS, 0)] {
        assert!(!view.to_string().contains("private-key"));
        assert!(!view.to_string().contains("Compute two plus three"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_corrections_use_new_tickets_and_cannot_borrow_more_allowance() {
    for (allowance, exit) in [("1", 2), ("2", 0)] {
        let temp = tempdir().unwrap();
        let root = temp.path();
        let ep = server("gateway-repair").await;
        let port = reqwest::Url::parse(&ep.url)
            .unwrap()
            .port()
            .unwrap()
            .to_string();
        call(
            root,
            &[
                "swarm",
                "init",
                "plan",
                "--gateway-model",
                "studio/model:free",
                "--gateway-port",
                &port,
                "--requests",
                allowance,
            ],
            0,
        );
        let execute = |args: &[&str]| {
            let res = cmd(root, args).env("RR_CLIENT_KEY", KEY).output().unwrap();
            serde_json::from_str::<Value>(&output(res, exit)).unwrap()
        };
        let result = execute(&[CLOUD_RUN, &["--repair-once"]].concat());
        let count = allowance.parse::<usize>().unwrap();
        assert_eq!(result["providers"][0]["verified_zero"], count);
        assert_eq!(result["providers"][0]["remaining"], 0);
        assert_eq!(result["tasks"][0]["attempt"], count);
        assert!(
            result["tasks"][0]["gateway_ticket"]
                .as_str()
                .unwrap()
                .ends_with(&format!("-{count}"))
        );
        if exit == 2 {
            assert_eq!(result["tasks"][0]["state"], "queued");
            assert_eq!(execute(RESUME)["counts"]["done"], 0);
        } else {
            assert_eq!(result["tasks"][0]["verdict"], "PASS");
        }
        assert_eq!(ep.count(), count);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rate_limits_keep_the_correction_and_its_authorizing_evidence() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let ep = server("throttle-repair").await;
    review_plan(root, &ep);
    let initial = run(root, &[RUN, &["--repair-once"]].concat(), 2);
    assert_eq!(initial["tasks"][0]["state"], "queued");
    let final_state = run(root, &[RESUME, &["--wait"]].concat(), 0);
    assert_eq!(final_state["counts"]["corrections"], 1);
    assert_eq!(final_state["tasks"][0]["attempt"], 4);
    assert_eq!(final_state["tasks"][0]["verdict"], "PASS");
    assert_eq!(ep.count(), 4);
    for (i, req) in ep.calls().iter().enumerate() {
        assert_eq!(
            req["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("Correction requested"),
            i >= 2
        );
    }
    assert!(run(root, REVIEW, 0)["digest"].is_string());
    let rejected = final_state["tasks"][0]["correction_for"].as_str().unwrap();
    assert!(rejected.contains("/2/"));
    fs::write(root.join("out").join(rejected), "{}").unwrap();
    call(root, REVIEW, 1);
    call(root, RESUME, 1);
    assert_eq!(ep.count(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_plan_cannot_gain_or_lose_authority_for_corrections() {
    for enabled in [false, true] {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let ep = server("ok").await;
        review_plan(root, &ep);
        let mut args = RUN.to_vec();
        if enabled {
            args.push("--repair-once");
        }
        run(root, &args, 0);
        let path = root.join("out/swarm.json");
        let mut manifest = load(&path);
        if !enabled {
            assert!(manifest.get("repair_once").is_none());
        }
        manifest["repair_once"] = json!(!enabled);
        fs::write(path, manifest.to_string()).unwrap();
        for cmd in [REVIEW, STATUS, RESUME] {
            call(root, cmd, 1);
        }
        assert_eq!(ep.count(), 1);
    }
}
