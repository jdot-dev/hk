//! Black-box clients. Exercise the same fixtures as the swarm CLI, without an agent profile.
use super::*;
use std::process::Stdio;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdout},
    time::timeout,
};

const CLIENT: &str = "synthetic-local-client-only-123456789";
const WAIT: Duration = Duration::from_secs(8);

fn launch(root: &Path, args: &[&str]) -> Child {
    tokio::process::Command::from(cmd(root, args))
        .env("HK_CLIENT_KEY", CLIENT)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

struct Mcp {
    child: Child,
    stdout: Lines<BufReader<ChildStdout>>,
    id: u32,
}

impl Mcp {
    async fn open(root: &Path, args: &[&str], expected: &[&str]) -> Self {
        let mut child = launch(root, args);
        let stdout = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut client = Self {
            child,
            stdout,
            id: 0,
        };
        let hello = client.send("initialize", json!({
            "protocolVersion":"2025-11-25", "clientInfo":{"name":"fixture","version":"1"}, "capabilities":{}
        })).await;
        assert_eq!(hello["result"]["serverInfo"]["name"], "hk");
        client.send("notifications/initialized", json!({})).await;
        let result = client.send("tools/list", json!({})).await;
        let mut tools: Vec<_> = result["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        tools.sort();
        assert_eq!(tools, expected);
        client
    }

    async fn send(&mut self, method: &str, params: Value) -> Value {
        let mut message = json!({"jsonrpc":"2.0","method":method,"params":params});
        if !method.starts_with("notifications/") {
            self.id += 1;
            message["id"] = json!(self.id);
        }
        self.child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
        if message.get("id").is_none() {
            return Value::Null;
        }
        let line = timeout(WAIT, self.stdout.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        for private in [KEY, CLIENT, "ROUTER_TOKEN", "private-source", "tasks.jsonl"] {
            assert!(!line.contains(private), "leaked {private}");
        }
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["id"], self.id);
        response
    }

    async fn call(&mut self, name: &str, args: Value) -> Value {
        let v = self
            .send("tools/call", json!({"name":name,"arguments":args}))
            .await;
        assert_eq!(v["result"]["isError"], false, "{v}");
        v["result"]["structuredContent"].clone()
    }

    async fn reject(&mut self, name: &str, args: Value) {
        let v = self
            .send("tools/call", json!({"name":name,"arguments":args}))
            .await;
        assert!(
            v.get("error").is_some() || v["result"]["isError"] == true,
            "{v}"
        );
    }

    async fn close(mut self) {
        drop(self.child.stdin.take());
        let out = timeout(WAIT, self.child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_exposes_only_the_bound_plan_and_keeps_the_frozen_prompt() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let local = server("ok").await;
    let cloud = server("ok").await;
    let mut private = task(root, "item", false);
    private["prompt"] = json!("private-source");
    plan(
        root,
        &[cloud.provider(true), local.provider(false)],
        &[private],
    );
    let mut preview = Mcp::open(root, &["mcp", "--plan", "plan"], &["hk_preview"]).await;
    assert_eq!(
        preview.call("hk_preview", json!({})).await["can_start"],
        false
    );
    preview.reject("hk_start", json!({})).await;
    preview.reject("hk_status", json!({})).await;
    preview.close().await;
    assert_eq!(local.gets.load(Ordering::SeqCst), 0);

    let mut client = Mcp::open(
        root,
        &[
            "mcp",
            "--plan",
            "plan",
            "--start-in",
            "out",
            "--allow-cloud",
        ],
        &["hk_preview", "hk_review", "hk_start", "hk_status"],
    )
    .await;
    let view = client.call("hk_preview", json!({})).await;
    assert_eq!(view["tasks"][0]["eligible"], json!(["local"]));
    assert!(view.get("pool").is_none());
    client.reject("hk_start", json!({"out":"another"})).await;
    client.reject("hk_status", json!({})).await;
    assert!(!root.join("out").exists());
    plan(
        root,
        &[cloud.provider(true)],
        &[task(root, "swapped", true)],
    );
    assert_eq!(client.call("hk_start", json!({})).await["started"], true);
    assert_eq!(client.call("hk_start", json!({})).await["started"], false);
    timeout(WAIT, async {
        loop {
            let status = client.call("hk_status", json!({})).await;
            if status["active"] == false {
                assert_eq!(status["counts"]["done"], 1, "{status}");
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let summary = client.call("hk_review", json!({})).await;
    assert_eq!(summary, run(root, REVIEW, 0));
    assert!(!summary.to_string().contains("GOOD answer"));
    client
        .reject("hk_review", json!({"task":"item","with_brief":true}))
        .await;
    client
        .reject("hk_review", json!({"task":"item","limit":1}))
        .await;
    client.reject("hk_approve", json!({})).await;
    client.close().await;
    assert_eq!((local.count(), cloud.count()), (1, 0));
    assert!(local.calls()[0].to_string().contains("private-source"));

    let mut reader = Mcp::open(root, &["mcp", "--run", "out"], &["hk_review", "hk_status"]).await;
    reader.reject("hk_start", json!({})).await;
    let answer = reader.call("hk_review", json!({"task":"item"})).await;
    assert_eq!(answer["untrusted_answer"], "GOOD answer");
    assert!(answer.get("untrusted_brief").is_none());
    fs::write(
        root.join("out").join(answer["receipt"].as_str().unwrap()),
        "{}",
    )
    .unwrap();
    reader.reject("hk_review", json!({})).await;
    reader.reject("hk_review", json!({"task":"item"})).await;
    reader.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_stdio_while_waiting_releases_the_run_without_spending_a_request() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let local = server("ok").await;
    local.busy.store(true, Ordering::SeqCst);
    plan(root, &[local.provider(false)], &[task(root, "one", false)]);
    let args = ["mcp", "--plan", "plan", "--start-in", "out", "--wait"];
    let mut client = Mcp::open(
        root,
        &args,
        &["hk_preview", "hk_review", "hk_start", "hk_status"],
    )
    .await;
    assert_eq!(client.call("hk_preview", json!({})).await["wait"], true);
    assert_eq!(client.call("hk_start", json!({})).await["started"], true);
    timeout(WAIT, async {
        loop {
            let status = client.call("hk_status", json!({})).await;
            if status["phase"] == "waiting" {
                assert_eq!(status["active"], true);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    client.close().await;
    assert_eq!(run(root, STATUS, 0)["phase"], "paused");
    assert_eq!(local.count(), 0);
    let restart = cmd(root, &args).output().unwrap();
    assert!(String::from_utf8_lossy(&restart.stderr).contains("unused --start-in"));
    local.busy.store(false, Ordering::SeqCst);
    assert_eq!(run(root, RESUME, 0)["counts"]["done"], 1);
    assert_eq!(local.count(), 1);
}

#[test]
fn only_trusted_tool_free_plans_can_be_started_and_http_requires_a_separate_key() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    call(root, &["swarm", "init", "plan"], 0);
    for key in ["", "short", "spaces are not valid in a bearer key"] {
        let result = cmd(root, &["serve", "--plan", "plan"])
            .env("HK_CLIENT_KEY", key)
            .output()
            .unwrap();
        assert!(!result.status.success() && result.stdout.is_empty());
    }
    let mut item = task(root, "reader", false);
    item["tools"] = json!(["read_file"]);
    item["result_file"] = Value::Null;
    item["accept"] = json!([]);
    fs::write(root.join("plan/tasks.jsonl"), item.to_string()).unwrap();
    let error = cmd(root, &["mcp", "--plan", "plan", "--start-in", "out"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&error.stderr).contains("tool-free"));
    assert!(!root.join("out").exists());
}

async fn serve(root: &Path, args: &[&str]) -> (Child, String) {
    let mut child = launch(root, args);
    let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
    let line = timeout(WAIT, lines.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let url = line.strip_prefix("HK listening on ").unwrap();
    assert!(url.starts_with("http://127.0.0.1:") && url.ends_with("/v1"));
    assert!(!url.contains(CLIENT));
    (child, url.to_owned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_checks_access_limits_input_and_serializes_concurrent_starts() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let cloud = server("slow").await;
    plan(root, &[cloud.provider(true)], &[task(root, "one", true)]);
    let reused_key =
        tokio::process::Command::from(cmd(root, &["serve", "--plan", "plan", "--start-in", "out"]))
            .env("ROUTER_TOKEN", CLIENT)
            .env("HK_CLIENT_KEY", CLIENT)
            .kill_on_drop(true)
            .output();
    let error = timeout(WAIT, reused_key).await.unwrap().unwrap();
    assert!(String::from_utf8_lossy(&error.stderr).contains("separate HTTP and provider"));
    assert!(!String::from_utf8_lossy(&error.stderr).contains(CLIENT));
    let (mut child, url) = serve(
        root,
        &[
            "serve",
            "--plan",
            "plan",
            "--start-in",
            "out",
            "--allow-cloud",
        ],
    )
    .await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .build()
        .unwrap();
    let get = |path: &str| client.get(format!("{url}/{path}")).bearer_auth(CLIENT);
    let start = || client.post(format!("{url}/start")).bearer_auth(CLIENT);
    for req in [
        client.get(format!("{url}/preview")),
        client.post(format!("{url}/start")).json(&json!({})),
        get("preview").bearer_auth(CLIENT),
        client.get(format!("{url}/status")).bearer_auth("wrong"),
    ] {
        assert_eq!(req.send().await.unwrap().status(), 401);
    }
    for req in [
        get("preview?allow_cloud=true"),
        get("review?with_brief=true"),
        get("review?task=one&task=two"),
        get("preview").header("origin", "https://client.invalid"),
        start().json(&json!({"plan":"elsewhere"})),
        start().json(&json!([])),
        start().json(&json!({"data":"a".repeat(1024)})),
        start().body("{}"),
    ] {
        assert_eq!(req.send().await.unwrap().status(), 400);
    }
    let response = get("preview").send().await.unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    let info: Value = response.json().await.unwrap();
    assert_eq!(info["tasks"][0]["cloud_eligible"], true);
    assert_eq!(info["can_start"], true);
    assert!(!info.to_string().contains("ROUTER_TOKEN"));
    assert_eq!(get("status").send().await.unwrap().status(), 409);
    assert_eq!(cloud.gets.load(Ordering::SeqCst), 0);
    assert!(!root.join("out").exists());

    let launch = async || {
        let resp = start().json(&json!({})).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        resp.json::<Value>().await.unwrap()["started"]
            .as_bool()
            .unwrap()
    };
    let (first, second) = tokio::join!(launch(), launch());
    assert_ne!(first, second);
    timeout(WAIT, async {
        loop {
            let status = get("status")
                .send()
                .await
                .unwrap()
                .json::<Value>()
                .await
                .unwrap();
            if status["active"] == false {
                assert_eq!(status["counts"]["done"], 1, "{status}");
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let summary = get("review?offset=0&limit=1")
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(summary["digest"], run(root, REVIEW, 0)["digest"]);
    assert_eq!(get("review?limit=0").send().await.unwrap().status(), 409);
    let answer = get("review?task=one")
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(answer["untrusted_answer"], "GOOD answer");
    assert_eq!(cloud.count(), 1);
    child.kill().await.unwrap();
    let (mut reader, url) = serve(root, &["serve", "--run", "out"]).await;
    let response = client
        .post(format!("{url}/start"))
        .bearer_auth(CLIENT)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
    assert_eq!(cloud.count(), 1);
    reader.kill().await.unwrap();
}
