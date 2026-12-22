//! Retries after side effects, blocked retries, and requested-versus-served model attribution.

use hsk_super::{
    AttemptAction, AttemptRecord, HermesWorker, RETRY_BLOCKED_SIDE_EFFECTS, RunConfig, RunSummary,
    SubprocessWorker, Worker, async_trait, run_all, summarize,
};
use hsk_types::*;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

fn spec(workdir: &Path, id: &str, tools: Vec<ToolName>) -> TaskSpec {
    TaskSpec {
        accept: vec![],
        id: id.into(),
        prompt: "a synthetic task".into(),
        workdir: workdir.into(),
        policy: Policy {
            name: "test".into(),
            system_prompt: "test".into(),
            tool_descriptions: BTreeMap::new(),
            temperature: None,
            max_output_tokens: None,
        },
        route: ModelRoute {
            base_url: "http://unused.invalid".into(),
            model: "mock".into(),
            api_key_env: None,
        },
        limits: Limits::default(),
        tools,
        result_file: None,
        metadata: BTreeMap::new(),
        depends_on: vec![],
        context_from_deps: true,
    }
}

fn config(root: &Path) -> RunConfig {
    RunConfig {
        run_id: "side-effects".into(),
        out_dir: root.join("run"),
        concurrency: 1,
        max_attempts: 3,
        run_deadline_secs: None,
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
            completion_tokens: 1,
            total_tokens: 2,
        },
        started_at: now_rfc3339(),
        ended_at: now_rfc3339(),
        wall_ms: 0,
        error: None,
        served_models: vec!["mock".into()],
        files_written: vec![],
    }
}

fn rate_limited(spec: &TaskSpec) -> TaskResult {
    let mut failed = result(spec, Status::Failed);
    failed.error = Some(ErrorInfo {
        retry_after_ms: Some(0),
        kind: "rate_limited".into(),
        message: "synthetic 429".into(),
        retryable: true,
    });
    failed
}

fn attempts(root: &Path, id: &str) -> Vec<AttemptRecord> {
    serde_json::from_slice(
        &fs::read(root.join("run/tasks").join(id).join("attempts.json")).unwrap(),
    )
    .unwrap()
}

fn json(root: &Path, id: &str, name: &str) -> serde_json::Value {
    serde_json::from_slice(&fs::read(root.join("run/tasks").join(id).join(name)).unwrap()).unwrap()
}

fn write_event(path: &Path, event: &WorkerEvent) {
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(file, "{}", canonical_json(event)).unwrap();
}

fn assert_clean(summary: &RunSummary, root: &Path) {
    assert!(summary.errors.is_empty(), "{:?}", summary.errors);
    assert!(summary.finished);
    assert_eq!(&summarize(root.join("run")), summary);
}

type Plan = Box<dyn Fn(u32, &TaskSpec, &Path) -> TaskResult + Send + Sync>;

/// An in-process worker whose attempts follow a plan; records each attempt's workdir.
struct Scripted {
    kind: WorkerKind,
    workdirs: Mutex<Vec<PathBuf>>,
    plan: Plan,
}
impl Scripted {
    fn new(kind: WorkerKind, plan: Plan) -> Self {
        Self {
            kind,
            workdirs: Mutex::new(vec![]),
            plan,
        }
    }
    fn workdirs(&self) -> Vec<PathBuf> {
        self.workdirs.lock().unwrap().clone()
    }
}
#[async_trait]
impl Worker for Scripted {
    async fn run(&self, spec: TaskSpec, events: PathBuf, _: CancellationToken) -> TaskResult {
        let attempt = {
            let mut seen = self.workdirs.lock().unwrap();
            seen.push(spec.workdir.clone());
            seen.len() as u32
        };
        write_event(
            &events,
            &WorkerEvent::Started {
                ts: now_rfc3339(),
                task_id: spec.id.clone(),
                worker: self.info(),
            },
        );
        (self.plan)(attempt, &spec, &events)
    }
    fn info(&self) -> WorkerInfo {
        WorkerInfo {
            kind: self.kind.clone(),
            version: "test".into(),
            pid: std::process::id(),
            host: "test".into(),
        }
    }
}

fn workdir(root: &Path) -> PathBuf {
    let work = root.join("work");
    fs::create_dir(&work).unwrap();
    fs::write(work.join("input.txt"), "original input").unwrap();
    work
}

/// Attempt one writes `out.txt`, records a write_file call, then fails with a 429.
fn write_then_429(spec: &TaskSpec, events: &Path) -> TaskResult {
    fs::write(spec.workdir.join("out.txt"), "partial").unwrap();
    fs::write(spec.workdir.join("input.txt"), "clobbered").unwrap();
    write_event(
        events,
        &WorkerEvent::ToolCall {
            ts: now_rfc3339(),
            task_id: spec.id.clone(),
            turn: 1,
            tool: ToolName::WriteFile,
            args_sha256: "0".repeat(64),
        },
    );
    let mut failed = rate_limited(spec);
    failed.files_written = vec!["out.txt".into(), "input.txt".into()];
    failed
}

#[tokio::test]
async fn side_effecting_failure_retries_from_fresh_jail_and_records_history() {
    let temp = TempDir::new().unwrap();
    let work = workdir(temp.path());
    let task = spec(&work, "t", vec![ToolName::ReadFile, ToolName::WriteFile]);
    let worker = std::sync::Arc::new(Scripted::new(
        WorkerKind::Leaf,
        Box::new(|attempt, spec, events| {
            if attempt == 1 {
                return write_then_429(spec, events);
            }
            // The retry sees the original inputs and none of attempt one's writes.
            assert_eq!(
                fs::read_to_string(spec.workdir.join("input.txt")).unwrap(),
                "original input"
            );
            assert!(!spec.workdir.join("out.txt").exists());
            fs::write(spec.workdir.join("out.txt"), "final").unwrap();
            let mut done = result(spec, Status::Done);
            done.files_written = vec!["out.txt".into()];
            done
        }),
    ));
    let summary = run_all(
        config(temp.path()),
        vec![task],
        worker.clone(),
        CancellationToken::new(),
    )
    .await;
    assert_clean(&summary, temp.path());
    assert_eq!((summary.done, summary.failed), (1, 0));
    assert_eq!(summary.side_effects_discarded, 1);
    assert_eq!(summary.retry_blocked_side_effects, 0);

    let jail = fs::canonicalize(temp.path().join("run/tasks/t"))
        .unwrap()
        .join("jail-2");
    assert_eq!(worker.workdirs(), vec![work.clone(), jail.clone()]);
    assert_eq!(fs::read_to_string(jail.join("out.txt")).unwrap(), "final");

    let history = attempts(temp.path(), "t");
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].action, AttemptAction::RetryFreshJail);
    assert!(history[0].side_effects_discarded);
    assert_eq!(history[0].next_workdir.as_deref(), Some(jail.as_path()));
    assert_eq!(history[0].error_kind.as_deref(), Some("rate_limited"));
    assert_eq!(history[0].side_effects.mutating_tool_calls, 1);
    assert_eq!(
        history[0].side_effects.jail_changes,
        vec![PathBuf::from("input.txt"), PathBuf::from("out.txt")]
    );
    assert_eq!(history[1].action, AttemptAction::Final);
    assert_eq!(history[1].workdir, jail);
    assert!(!history[1].side_effects_discarded);

    let receipt = json(temp.path(), "t", "receipt.json");
    assert_eq!(receipt["attempt"], 2);
    assert_eq!(receipt["workdir"], jail.display().to_string());
    assert!(
        temp.path()
            .join("run/tasks/t/result.attempt-1.json")
            .exists()
    );
}

#[tokio::test]
async fn clean_429_retry_is_unchanged_for_confined_and_unconfined_workers() {
    for kind in [WorkerKind::Leaf, WorkerKind::Hermes, WorkerKind::External] {
        let temp = TempDir::new().unwrap();
        let work = workdir(temp.path());
        let task = spec(&work, "t", vec![ToolName::ReadFile, ToolName::WriteFile]);
        let worker = std::sync::Arc::new(Scripted::new(
            kind.clone(),
            Box::new(|attempt, spec, _| {
                if attempt == 1 {
                    rate_limited(spec)
                } else {
                    result(spec, Status::Done)
                }
            }),
        ));
        let summary = run_all(
            config(temp.path()),
            vec![task],
            worker.clone(),
            CancellationToken::new(),
        )
        .await;
        assert_clean(&summary, temp.path());
        assert_eq!(summary.done, 1, "{kind:?}");
        assert_eq!(summary.side_effects_discarded, 0);
        assert_eq!(worker.workdirs(), vec![work.clone(), work.clone()]);
        let history = attempts(temp.path(), "t");
        assert_eq!(history[0].action, AttemptAction::Retry);
        assert!(history[0].side_effects.is_empty());
        assert_eq!(history[1].action, AttemptAction::Final);
        assert!(!temp.path().join("run/tasks/t/jail-2").exists());
        assert!(
            json(temp.path(), "t", "receipt.json")
                .get("workdir")
                .is_none()
        );
        assert!(
            temp.path()
                .join("run/tasks/t/result.attempt-1.json")
                .exists()
        );
    }
}

#[tokio::test]
async fn unconfined_or_unsnapshotted_side_effects_block_the_retry() {
    // An external worker may have acted outside the jail; a leaf without write tools has no snapshot.
    for (kind, tools) in [
        (WorkerKind::External, vec![ToolName::WriteFile]),
        (WorkerKind::Leaf, vec![ToolName::ReadFile]),
    ] {
        let temp = TempDir::new().unwrap();
        let work = workdir(temp.path());
        let task = spec(&work, "t", tools);
        let worker = std::sync::Arc::new(Scripted::new(
            kind.clone(),
            Box::new(|attempt, spec, events| {
                assert_eq!(attempt, 1, "a blocked task must not be retried");
                write_then_429(spec, events)
            }),
        ));
        let summary = run_all(
            config(temp.path()),
            vec![task],
            worker.clone(),
            CancellationToken::new(),
        )
        .await;
        assert_clean(&summary, temp.path());
        assert_eq!((summary.done, summary.failed), (0, 1), "{kind:?}");
        assert_eq!(summary.retry_blocked_side_effects, 1);
        assert_eq!(worker.workdirs().len(), 1);
        let final_result: TaskResult =
            serde_json::from_value(json(temp.path(), "t", "result.json")).unwrap();
        let error = final_result.error.unwrap();
        assert_eq!(error.kind, RETRY_BLOCKED_SIDE_EFFECTS);
        assert!(!error.retryable);
        assert!(error.message.contains("rate_limited"), "{}", error.message);
        let history = attempts(temp.path(), "t");
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].action, AttemptAction::RetryBlocked);
        assert_eq!(history[0].error_kind.as_deref(), Some("rate_limited"));
        assert!(!history[0].side_effects.is_empty());
        assert!(
            !temp
                .path()
                .join("run/tasks/t/result.attempt-1.json")
                .exists()
        );
    }
}

fn script(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("fake.sh");
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

fn hermes(bin: PathBuf) -> HermesWorker {
    let mut worker = HermesWorker::new(bin, "test", 3);
    worker.grace_period = Duration::from_millis(500);
    worker
}

#[tokio::test]
async fn hermes_mutating_tool_use_blocks_retry_but_read_only_tool_use_retries() {
    for (tool, blocked) in [("terminal", true), ("read_file", false)] {
        let temp = TempDir::new().unwrap();
        let bin_dir = TempDir::new().unwrap();
        let work = workdir(temp.path());
        // Attempt one reports a tool use and exits 75 (retryable) without a result record.
        let bin = script(
            bin_dir.path(),
            &format!(
                r#"count="{counter}"
n=$(cat "$count" 2>/dev/null || echo 0); n=$((n+1)); echo "$n" > "$count"
printf '%s\n' '{{"type":"system","subtype":"init","model":"mock"}}'
if [ "$n" = 1 ]; then
  printf '%s\n' '{{"type":"tool_use","name":"{tool}"}}'
  exit 75
fi
printf '%s\n' '{{"type":"result","exit_code":0,"text":"done","turns":1}}'"#,
                counter = bin_dir.path().join("count").display()
            ),
        );
        let summary = run_all(
            config(temp.path()),
            vec![spec(&work, "h", vec![])],
            std::sync::Arc::new(hermes(bin)),
            CancellationToken::new(),
        )
        .await;
        assert_clean(&summary, temp.path());
        let history = attempts(temp.path(), "h");
        if blocked {
            assert_eq!((summary.done, summary.retry_blocked_side_effects), (0, 1));
            assert_eq!(history.len(), 1);
            assert_eq!(history[0].action, AttemptAction::RetryBlocked);
            assert_eq!(
                history[0].side_effects.unconfined_tool_uses,
                vec!["terminal".to_owned()]
            );
        } else {
            assert_eq!((summary.done, summary.retry_blocked_side_effects), (1, 0));
            assert_eq!(history.len(), 2);
            assert_eq!(history[0].action, AttemptAction::Retry);
            assert_eq!(history[1].action, AttemptAction::Final);
        }
    }
}

#[tokio::test]
async fn subprocess_leaf_retry_runs_in_fresh_jail_with_relocated_spec() {
    let temp = TempDir::new().unwrap();
    let bin_dir = TempDir::new().unwrap();
    let work = workdir(temp.path());
    let task = spec(&work, "s", vec![ToolName::WriteFile]);
    let mut failed = rate_limited(&task);
    failed.files_written = vec!["out.txt".into()];
    let mut done = result(&task, Status::Done);
    done.files_written = vec!["out.txt".into()];
    fs::write(bin_dir.path().join("fail.json"), canonical_json(&failed)).unwrap();
    fs::write(bin_dir.path().join("done.json"), canonical_json(&done)).unwrap();
    // $1 spec, $2 events, $3 result, $4 workdir; attempt one writes into the jail and exits 75.
    let bin = script(
        bin_dir.path(),
        &format!(
            r#"dir="{dir}"
n=$(cat "$dir/count" 2>/dev/null || echo 0); n=$((n+1)); echo "$n" > "$dir/count"
grep -o '"workdir":"[^"]*"' "$1" > "$dir/spec-workdir-$n"
pwd > "$dir/cwd-$n"
if [ "$n" = 1 ]; then
  echo partial > "$4/out.txt"
  cp "$dir/fail.json" "$3"
  exit 75
fi
test -e "$4/out.txt" && exit 9
echo final > "$4/out.txt"
cp "$dir/done.json" "$3""#,
            dir = bin_dir.path().display()
        ),
    );
    let mut worker = SubprocessWorker::new(
        bin,
        ["{spec}", "{events}", "{result}", "{workdir}"]
            .map(String::from)
            .to_vec(),
    );
    worker.leaf = true;
    worker.grace_period = Duration::from_millis(500);
    let summary = run_all(
        config(temp.path()),
        vec![task],
        std::sync::Arc::new(worker),
        CancellationToken::new(),
    )
    .await;
    assert_clean(&summary, temp.path());
    assert_eq!((summary.done, summary.side_effects_discarded), (1, 1));
    let jail = fs::canonicalize(temp.path().join("run/tasks/s"))
        .unwrap()
        .join("jail-2");
    let read = |name: &str| fs::read_to_string(bin_dir.path().join(name)).unwrap();
    assert_eq!(read("cwd-2").trim(), jail.display().to_string());
    assert!(read("spec-workdir-2").contains(&jail.display().to_string()));
    assert!(read("spec-workdir-1").contains(&work.display().to_string()));
    assert_eq!(fs::read_to_string(jail.join("out.txt")).unwrap(), "final\n");
    assert_eq!(
        fs::read_to_string(jail.join("input.txt")).unwrap(),
        "original input"
    );
    // The submitted spec stays immutable for receipts.
    let submitted: TaskSpec = serde_json::from_value(json(temp.path(), "s", "spec.json")).unwrap();
    assert_eq!(submitted.workdir, work);
    assert_eq!(summary.models["s"].served_models, vec!["mock".to_owned()]);
    assert_eq!(summary.models["s"].warning, None);
}

#[tokio::test]
async fn served_models_are_attributed_for_both_adapters_with_family_warning() {
    let temp = TempDir::new().unwrap();
    let bin_dir = TempDir::new().unwrap();
    let work = workdir(temp.path());
    let mut task = spec(&work, "h", vec![]);
    task.route.model = "claude-sonnet-4".into();
    let bin = script(
        bin_dir.path(),
        r#"printf '%s\n' '{"type":"system","subtype":"init","model":"openai/gpt-5.1"}' '{"type":"result","exit_code":0,"text":"done","turns":1}'"#,
    );
    let summary = run_all(
        config(temp.path()),
        vec![task],
        std::sync::Arc::new(hermes(bin)),
        CancellationToken::new(),
    )
    .await;
    assert_clean(&summary, temp.path());
    let attribution = &summary.models["h"];
    assert_eq!(attribution.requested_model, "claude-sonnet-4");
    assert_eq!(attribution.served_models, vec!["openai/gpt-5.1".to_owned()]);
    let warning = attribution.warning.as_deref().unwrap();
    assert!(
        warning.contains("not the requested claude family"),
        "{warning}"
    );
    assert_eq!(summary.model_warnings, 1);
    let receipt = json(temp.path(), "h", "receipt.json");
    assert_eq!(receipt["route"]["model"], "claude-sonnet-4");
    assert_eq!(
        receipt["served_models"],
        serde_json::json!(["openai/gpt-5.1"])
    );
    assert_eq!(receipt["model_warning"], warning);

    // The subprocess leaf adapter carries served_models from the worker's own result.
    let temp = TempDir::new().unwrap();
    let work = workdir(temp.path());
    let task = spec(&work, "s", vec![]);
    let mut done = result(&task, Status::Done);
    done.served_models = vec!["mock".into(), "provider/mock-large".into()];
    fs::write(bin_dir.path().join("done.json"), canonical_json(&done)).unwrap();
    let bin = script(
        bin_dir.path(),
        &format!(r#"cp "{}/done.json" "$1""#, bin_dir.path().display()),
    );
    let mut worker = SubprocessWorker::new(bin, vec!["{result}".into()]);
    worker.leaf = true;
    let summary = run_all(
        config(temp.path()),
        vec![task],
        std::sync::Arc::new(worker),
        CancellationToken::new(),
    )
    .await;
    assert_clean(&summary, temp.path());
    assert_eq!(
        summary.models["s"].served_models,
        vec!["mock".to_owned(), "provider/mock-large".to_owned()]
    );
    assert_eq!(summary.models["s"].warning, None);
    assert_eq!(summary.model_warnings, 0);
    let receipt = json(temp.path(), "s", "receipt.json");
    assert_eq!(
        receipt["served_models"],
        serde_json::json!(["mock", "provider/mock-large"])
    );
    assert!(receipt.get("model_warning").is_none());
}
