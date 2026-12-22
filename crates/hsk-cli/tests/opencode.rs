//! Exercise the real HK entry point with a hermetic native CLI stand-in.

use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::{Command, Output},
};
use tempfile::TempDir;

const DRAFT: &str = "opencode/deepseek-v4.1-flash-free";
const REVIEW: &str = "opencode/nemotron-3.5-lightning-free";

fn setup() -> TempDir {
    let root = tempfile::tempdir().unwrap();
    let script = root.path().join("fake oc");
    fs::write(&script, r#"#!/bin/sh
set -eu
env | grep -Eq '^(HSK_PRIVATE_ENV_KEYS|PRIVATE_TEST|ROUTE_KEY|OTHER_KEY)=' && exit 97
if [ "$1" = models ]; then
  test "$2" = --standalone
  printf '%s\n' opencode/deepseek-v4.1-flash-free opencode/nemotron-3.5-lightning-free \
    opencode/deepseek-v4.1-flash opencode/nemotron-3.5-lightning-free \
    other/nope-free opencode/free opencode/x/y-free opencode/id#variant-free opencode/fake-free:paid
  exit 0
fi
test "$#" -eq 11
test "$1 $2 $3 $4 $5 $6 $7 $8" = "run --standalone --format json --archived --agent hk-swarm --title"
shift 8
test "$2" = --model
test "$1" = "$(basename "$PWD")"
echo "$3" >> launches
printf '%s' "$OPENCODE_CONFIG_CONTENT" > settings
if [ "$1" = hang ]; then
    echo $$ > pid
    exec sleep 30
fi
cat > prompt
echo '{"type":"step_start"}'
case "$1" in
    rate)
        echo '{"type":"tool_use","part":{"tool":"read"}}'
        echo '{"type":"error","error":{"data":{"statusCode":429}}}'
        exit 1;;
    draft)
        echo '{"type":"text","part":{"text":"discard this"}}'
        echo '{"type":"tool_use","part":{"tool":"read"}}'
        echo '{"type":"step_finish","part":{"reason":"tool-calls","cost":0,"tokens":{"input":3,"output":1,"cache":{"read":5,"write":2}}}}'
        echo '{"type":"step_start"}';;
esac
echo '{"type":"text","part":{"text":"GOOD"}}'
test "$1" != incomplete || exit 0
echo '{"type":"step_finish","part":{"reason":"stop","cost":0,"tokens":{"input":4,"output":2,"reasoning":1}}}'
case "$1" in
    badexit) exit 1;;
    error) echo '{"type":"error","error":{"data":{"message":"sensitive body"}}}';;
esac
"#).unwrap();
    fs::set_permissions(script, fs::Permissions::from_mode(0o700)).unwrap();
    root
}

fn spec(root: &Path, id: &str) -> Value {
    let work = root.join(id);
    fs::create_dir_all(&work).unwrap();
    json!({
        "id": id, "prompt": "line one\n--auto $(never run this)", "workdir": work,
        "route": {"model": DRAFT, "base_url": "http://unused.invalid", "api_key_env": "ROUTE_KEY"},
        "policy": {"name":"worker", "system_prompt":"policy text"},
        "limits": {"wall_clock_secs":4}, "tools":["read_file"],
        "result_file":"answer.txt",
        "accept":[{"type":"must_match", "path":"answer.txt", "pattern":"^GOOD$"}]
    })
}

fn hk(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_hk"));
    cmd.current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("PATH", "/usr/bin:/bin")
        .env("HSK_PRIVATE_ENV_KEYS", r#"["PRIVATE_TEST"]"#)
        .env("PRIVATE_TEST", "private")
        .env("OPENCODE_CONFIG_CONTENT", r#"{"theme":"inherited"}"#)
        .args(["opencode", "--opencode-bin", "./fake oc"]);
    cmd
}

fn run(root: &Path, specs: &[Value], args: &[&str]) -> Output {
    let lines = specs
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(root.join("tasks.jsonl"), lines).unwrap();
    let mut cmd = hk(root);
    if specs
        .iter()
        .any(|s| s["route"]["api_key_env"] == "OTHER_KEY")
    {
        cmd.env("OTHER_KEY", "also-private");
    }
    cmd.env("ROUTE_KEY", "not-for-opencode")
        .args([
            "run",
            "--tasks",
            "tasks.jsonl",
            "--out",
            "out",
            "--concurrency",
            "2",
        ])
        .args(args)
        .output()
        .unwrap()
}

fn read(root: &Path, file: &str) -> Value {
    serde_json::from_slice(&fs::read(root.join(file)).unwrap()).unwrap()
}

#[test]
fn catalog_and_check_never_launch_workers() {
    let dir = setup();
    let root = dir.path();
    let list = hk(root).args(["models", "--json"]).output().unwrap();
    assert!(list.status.success(), "{list:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&list.stdout).unwrap(),
        json!([DRAFT, REVIEW])
    );
    let result = run(root, &[spec(root, "one")], &["--check", "--model", REVIEW]);
    assert!(result.status.success(), "{result:?}");
    assert_eq!(
        String::from_utf8(result.stdout).unwrap(),
        format!("one\t{REVIEW}\n")
    );
    let mut invalid = spec(root, "one");
    invalid["depends_on"] = json!(["unresolved"]);
    let result = run(root, &[invalid], &["--check"]);
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("unknown dependency"),
        "{result:?}"
    );
    assert!(!root.join("out").exists() && !root.join("one/launches").exists());
}

#[test]
fn rejects_entire_batch_before_any_prompt_for_unavailable_paid_mutating_or_judge_tasks() {
    let dir = setup();
    let root = dir.path();
    let first = spec(root, "first");
    let second = spec(root, "second");
    for model in [
        "opencode/stale-free",
        "opencode/deepseek-v4.1-flash",
        "other/nope-free",
    ] {
        let mut bad = second.clone();
        bad["route"]["model"] = json!(model);
        let result = run(root, &[first.clone(), bad], &[]);
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("unavailable"),
            "{result:?}"
        );
    }
    let mut write = second.clone();
    write["tools"] = json!(["write_file"]);
    let result = run(root, &[first.clone(), write], &[]);
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("write_file"),
        "{result:?}"
    );
    let mut judge = second;
    judge["accept"] = json!([{"type":"judge","route":{"model":"other","base_url":"http://unused.invalid"},"criteria":"ok","inputs":["answer.txt"]}]);
    let result = run(root, &[first, judge], &[]);
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("judge"),
        "{result:?}"
    );
    assert!(!root.join("out").exists() && !root.join("first/launches").exists());
}

#[test]
fn native_dag_forwards_only_final_text_and_records_the_effective_routes() {
    let dir = setup();
    let root = dir.path();
    let mut review = spec(root, "review");
    review["route"]["model"] = json!(REVIEW);
    review["route"]["api_key_env"] = json!("OTHER_KEY");
    review["tools"] = json!([]);
    review["depends_on"] = json!(["draft"]);
    let result = run(root, &[review, spec(root, "draft")], &[]);
    assert!(result.status.success(), "{result:?}");
    let prompt = fs::read_to_string(root.join("review/prompt")).unwrap();
    assert!(prompt.starts_with("policy text\n\nline one\n--auto $(never run this)"));
    assert!(prompt.contains("GOOD") && !prompt.contains("discard this"));
    for (id, model) in [("draft", DRAFT), ("review", REVIEW)] {
        let receipt = read(root, &format!("out/tasks/{id}/receipt.json"));
        assert_eq!(receipt["accepted"], true);
        assert_eq!(
            receipt["route"],
            json!({"model":model, "base_url":"opencode://native"})
        );
        assert_eq!(receipt["served_models"], json!([]));
        let settings = read(root, &format!("{id}/settings"));
        assert_eq!(settings["small_model"], model);
        assert_eq!(settings["theme"], "inherited");
        let permissions = &settings["agent"]["hk-swarm"]["permission"];
        assert_eq!(permissions["*"], "deny");
        assert_eq!(permissions.get("read").is_some(), id == "draft");
        assert_eq!(
            fs::read_to_string(root.join(id).join("launches")).unwrap(),
            format!("{model}\n")
        );
    }
    let draft = read(root, "out/tasks/draft/result.json");
    assert_eq!(draft["turns"], 2);
    assert_eq!(
        draft["usage"],
        json!({"prompt_tokens":14,"completion_tokens":4,"total_tokens":18})
    );
    assert_eq!(draft["files_written"], json!(["answer.txt"]));
    assert_eq!(
        read(root, "out/tasks/draft/tool-uses.json"),
        json!(["read"])
    );
}

#[test]
fn partial_error_and_nonzero_exit_cannot_write_or_release_dependents() {
    let dir = setup();
    let root = dir.path();
    let mut specs: Vec<_> = ["incomplete", "badexit", "error"]
        .iter()
        .map(|id| spec(root, id))
        .collect();
    let mut dependent = spec(root, "blocked");
    dependent["depends_on"] = json!(["error"]);
    specs.push(dependent);
    let result = run(root, &specs, &[]);
    assert_eq!(result.status.code(), Some(1));
    for id in ["incomplete", "badexit", "error"] {
        let result = read(root, &format!("out/tasks/{id}/result.json"));
        assert_eq!(result["status"], "failed");
        assert!(!result.to_string().contains("sensitive body"));
        assert!(!root.join(id).join("answer.txt").exists());
    }
    assert!(!root.join("blocked/launches").exists());
}

#[test]
fn time_limits_cover_blocked_stdin() {
    let dir = setup();
    let root = dir.path();
    let mut hang = spec(root, "hang");
    hang["prompt"] = json!("x".repeat(1024 * 1024));
    hang["limits"]["wall_clock_secs"] = json!(1);
    let result = run(root, &[hang], &[]);
    assert_eq!(result.status.code(), Some(1));
    assert_eq!(
        read(root, "out/tasks/hang/result.json")["status"],
        "timed_out"
    );
    let pid = fs::read_to_string(root.join("hang/pid")).unwrap();
    assert!(!Path::new("/proc").join(pid.trim()).exists());
}

#[test]
fn invalid_result_symlinks_prevent_launch_even_for_valid_siblings() {
    let dir = setup();
    let root = dir.path();
    let escape = spec(root, "escape");
    fs::write(root.join("outside"), "safe").unwrap();
    symlink(root.join("outside"), root.join("escape/answer.txt")).unwrap();
    let result = run(root, &[spec(root, "sibling"), escape], &[]);
    assert_eq!(result.status.code(), Some(1));
    assert!(!root.join("sibling/launches").exists());
    assert!(!root.join("escape/launches").exists());
    assert_eq!(fs::read_to_string(root.join("outside")).unwrap(), "safe");
}

#[test]
fn explicit_rate_limit_after_external_tool_use_blocks_a_second_launch() {
    let dir = setup();
    let root = dir.path();
    let result = run(root, &[spec(root, "rate")], &["--max-attempts", "2"]);
    assert_eq!(result.status.code(), Some(1));
    let result = read(root, "out/tasks/rate/result.json");
    assert_eq!(result["error"]["kind"], "retry_blocked_side_effects");
    assert_eq!(
        fs::read_to_string(root.join("rate/launches"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}
