use hsk_super::{HermesWorker, SubprocessWorker, Worker};
use hsk_types::*;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

fn spec(root: &Path) -> TaskSpec {
    TaskSpec {
        accept: vec![],
        id: "script-task".into(),
        prompt: "synthetic prompt\nwith a second line".into(),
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
        limits: Limits {
            wall_clock_secs: 1,
            ..Limits::default()
        },
        tools: vec![],
        result_file: None,
        metadata: BTreeMap::new(),
        depends_on: vec![],
        context_from_deps: true,
    }
}
fn good_result(spec: &TaskSpec) -> TaskResult {
    TaskResult {
        acceptance_note: None,
        accepted: None,
        acceptance_usage: Default::default(),
        task_id: spec.id.clone(),
        status: Status::Done,
        final_text: Some("external answer".into()),
        turns: 2,
        usage: Usage {
            prompt_tokens: 2,
            completion_tokens: 3,
            total_tokens: 5,
        },
        started_at: now_rfc3339(),
        ended_at: now_rfc3339(),
        wall_ms: 0,
        error: None,
        served_models: vec![],
        files_written: vec![],
    }
}
fn script(root: &Path, body: &str) -> PathBuf {
    let path = root.join("fake worker.sh");
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}
fn prepare(root: &Path) -> (TaskSpec, PathBuf) {
    let spec = spec(root);
    let dir = root.join("task artifacts");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("spec.json"), canonical_json(&spec)).unwrap();
    fs::write(
        root.join("fixture.json"),
        canonical_json(&good_result(&spec)),
    )
    .unwrap();
    (spec, dir.join("events.jsonl"))
}
fn subprocess(root: &Path, body: &str) -> SubprocessWorker {
    let mut worker = SubprocessWorker::new(
        "/bin/sh",
        vec![
            script(root, body).display().to_string(),
            "{spec}".into(),
            "{events}".into(),
            "{result}".into(),
            "{task_id}".into(),
            "{workdir}".into(),
        ],
    );
    worker.grace_period = Duration::from_millis(500);
    worker
}

#[tokio::test]
async fn child_spec_keeps_output_paths_and_omits_grading_material() {
    let temp = TempDir::new().unwrap();
    let root = temp.path();
    let (mut task, events) = prepare(root);
    task.accept = vec![
        AcceptCheck::Exact {
            path: "report.md".into(),
            expected: "private-reference".into(),
        },
        AcceptCheck::Judge {
            route: ModelRoute {
                model: "private-judge".into(),
                ..task.route.clone()
            },
            criteria: "private-criteria".into(),
            inputs: vec!["report.md".into()],
        },
    ];
    let submitted = events.parent().unwrap().join("spec.json");
    let original = canonical_json(&task);
    fs::write(&submitted, &original).unwrap();
    let worker = subprocess(root, r#"cp "$1" observed.json && cp fixture.json "$3""#);
    let result = worker.run(task, events, CancellationToken::new()).await;
    assert_eq!(result.status, Status::Done);
    let observed = fs::read_to_string(root.join("observed.json")).unwrap();
    let child: TaskSpec = serde_json::from_str(&observed).unwrap();
    assert!(!observed.contains("private-"));
    assert!(
        matches!(&child.accept[..], [AcceptCheck::FileExists { path }] if path == Path::new("report.md"))
    );
    assert_eq!(fs::read_to_string(submitted).unwrap(), original);
}

#[tokio::test]
async fn subprocess_success_and_all_placeholders() {
    let temp = TempDir::new().unwrap();
    let (spec, events) = prepare(temp.path());
    let worker = subprocess(
        temp.path(),
        "printf '%s\\n' \"$@\" > argv\npwd > cwd\ncp fixture.json \"$3\"\nprintf 'worker events\\n' > \"$2\"\nprintf 'stdout log\\n'\nprintf 'stderr log\\n' >&2",
    );
    let result = worker
        .run(spec.clone(), events.clone(), CancellationToken::new())
        .await;
    assert_eq!(result.status, Status::Done);
    assert_eq!(result.final_text.as_deref(), Some("external answer"));
    let dir = events.parent().unwrap();
    let args: Vec<_> = fs::read_to_string(temp.path().join("argv"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        args,
        vec![
            dir.join("spec.json").display().to_string(),
            events.display().to_string(),
            dir.join("result.json").display().to_string(),
            spec.id,
            spec.workdir.display().to_string()
        ]
    );
    assert_eq!(
        fs::read_to_string(temp.path().join("cwd")).unwrap().trim(),
        temp.path().to_str().unwrap()
    );
    assert_eq!(fs::read_to_string(&events).unwrap(), "worker events\n");
    let log = fs::read_to_string(dir.join("worker.log")).unwrap();
    assert!(log.contains("stdout log") && log.contains("stderr log"));
    assert!(dir.join("result.json").exists());
}

#[tokio::test]
async fn subprocess_exit_missing_malformed_and_wrong_id_results() {
    for (body, expected_kind) in [
        ("cp fixture.json \"$3\"\nexit 7", "exit"),
        ("exit 0", "process"),
        ("printf 'not json' > \"$3\"", "process"),
        (
            "sed 's/script-task/wrong-task/g' fixture.json > \"$3\"",
            "process",
        ),
    ] {
        let temp = TempDir::new().unwrap();
        let (spec, events) = prepare(temp.path());
        let worker = subprocess(temp.path(), body);
        let result = worker.run(spec, events, CancellationToken::new()).await;
        assert_eq!(result.status, Status::Failed);
        assert_eq!(result.error.unwrap().kind, expected_kind);
    }
}

// The shell reaps its own child after TERM. The child ignores no signals; the test verifies
// that group signalling reaches it rather than just terminating the shell leader.
const CHILD_SCRIPT: &str = "sleep 300 &\nkid=$!\ntrap 'wait \"$kid\"; exit 0' TERM\nprintf '%s' \"$kid\" > child.pid\nprintf '%s' \"$$\" > leader.pid\nwait \"$kid\"";

fn assert_pid_gone(root: &Path, name: &str) {
    let pid: i32 = fs::read_to_string(root.join(name))
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
        Err(nix::errno::Errno::ESRCH),
        "process {pid} from {name} is still present"
    );
}

#[tokio::test]
async fn subprocess_timeout_kills_and_reaps_process_group() {
    let temp = TempDir::new().unwrap();
    let (spec, events) = prepare(temp.path());
    let worker = subprocess(temp.path(), CHILD_SCRIPT);
    let result = tokio::time::timeout(
        Duration::from_secs(4),
        worker.run(spec, events, CancellationToken::new()),
    )
    .await
    .unwrap();
    assert_eq!(result.status, Status::TimedOut);
    assert_pid_gone(temp.path(), "child.pid");
    assert_pid_gone(temp.path(), "leader.pid");
}

#[tokio::test]
async fn subprocess_escalates_to_sigkill_and_reaps_stubborn_leader() {
    let temp = TempDir::new().unwrap();
    let (spec, events) = prepare(temp.path());
    let worker = subprocess(
        temp.path(),
        "printf '%s' \"$$\" > leader.pid\ntrap '' TERM\nwhile :; do :; done",
    );
    let result = tokio::time::timeout(
        Duration::from_secs(4),
        worker.run(spec, events, CancellationToken::new()),
    )
    .await
    .unwrap();
    assert_eq!(result.status, Status::TimedOut);
    assert_pid_gone(temp.path(), "leader.pid");
}

#[tokio::test]
async fn subprocess_cancellation_kills_group_and_does_not_use_stale_result() {
    let temp = TempDir::new().unwrap();
    let (mut spec, events) = prepare(temp.path());
    spec.limits.wall_clock_secs = 300;
    let worker = subprocess(temp.path(), CHILD_SCRIPT);
    let cancel = CancellationToken::new();
    let run = tokio::spawn({
        let cancel = cancel.clone();
        let events = events.clone();
        let spec = spec.clone();
        async move { worker.run(spec, events, cancel).await }
    });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !temp.path().join("leader.pid").exists() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    cancel.cancel();
    assert_eq!(run.await.unwrap().status, Status::Cancelled);
    assert_pid_gone(temp.path(), "child.pid");
    assert_pid_gone(temp.path(), "leader.pid");
    let worker = subprocess(temp.path(), "exit 0");
    fs::write(
        events.parent().unwrap().join("result.json"),
        canonical_json(&good_result(&spec)),
    )
    .unwrap();
    assert_eq!(
        worker
            .run(spec, events, CancellationToken::new())
            .await
            .status,
        Status::Failed
    );
}

fn hermes(root: &Path, body: &str) -> HermesWorker {
    let mut worker = HermesWorker::new(
        "/bin/sh",
        script(root, &format!("set -- -p 'test profile' \"$@\"\n{body}"))
            .display()
            .to_string(),
        7,
    );
    worker.grace_period = Duration::from_millis(500);
    worker
}
const STREAM: &str = r#"printf '%s\n' "$@" > argv
pwd > cwd
printf 'stderr marker\n' >&2
cat <<'STREAM_END'
[composer-modes] synthetic noise
not JSON
[]
{"type":13}
{"text":"untyped"}
{"type":"text","text":"not the final text"}
{"type":"result","exit_code":0,"text":"old","tokens":{"input":1,"output":1,"total":2}}
{"type":"result","exit_code":0,"text":"last answer","tokens":{"input":7,"output":11,"total":18,"cache_read":999}}
STREAM_END"#;

#[tokio::test]
async fn hermes_exact_argv_workdir_last_result_usage_events_and_full_log() {
    for overrides in [false, true] {
        let temp = TempDir::new().unwrap();
        let (spec, events) = prepare(temp.path());
        let mut worker = hermes(temp.path(), STREAM);
        if overrides {
            worker.provider = Some("test provider".into());
            worker.model = Some("test model".into());
        }
        worker.extra_args = vec!["--extra".into(), "literal argument".into()];
        let result = worker
            .run(spec.clone(), events.clone(), CancellationToken::new())
            .await;
        assert_eq!(result.status, Status::Done, "{:?}", result.error);
        assert_eq!(result.final_text.as_deref(), Some("last answer"));
        assert_eq!(
            result.usage,
            Usage {
                prompt_tokens: 7,
                completion_tokens: 11,
                total_tokens: 18
            }
        );
        let args: Vec<_> = fs::read_to_string(temp.path().join("argv"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        let mut expected: Vec<String> = [
            "-p",
            "test profile",
            "chat",
            "--format",
            "stream-json",
            "--source",
            "tool",
            "--max-turns",
            "7",
            "--run-budget",
            "1",
        ]
        .map(str::to_owned)
        .to_vec();
        if overrides {
            expected.extend(["--provider", "test provider", "-m", "test model"].map(str::to_owned));
        }
        expected.extend([
            "--query-file".into(),
            events
                .parent()
                .unwrap()
                .join("query.txt")
                .display()
                .to_string(),
            "--extra".into(),
            "literal argument".into(),
        ]);
        assert_eq!(args, expected);
        assert_eq!(
            fs::read_to_string(temp.path().join("cwd")).unwrap().trim(),
            spec.workdir.to_str().unwrap()
        );
        assert_eq!(
            fs::read_to_string(events.parent().unwrap().join("query.txt")).unwrap(),
            spec.prompt
        );
        let log = fs::read_to_string(events.parent().unwrap().join("worker.log")).unwrap();
        for text in [
            "stderr marker",
            "[composer-modes] synthetic noise",
            "not JSON",
            "last answer",
            "cache_read",
        ] {
            assert!(log.contains(text), "{log}");
        }
        let lines: Vec<WorkerEvent> = fs::read_to_string(events)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(matches!(lines[0], WorkerEvent::Started { .. }));
        assert!(matches!(
            lines[1],
            WorkerEvent::Finished {
                status: Status::Done,
                ..
            }
        ));
    }
}

#[tokio::test]
async fn hermes_error_exit_mapping_and_missing_result() {
    for (body, retryable, message) in [
        (
            r#"echo '{"type":"result","exit_code":0,"error":"bad thing","text":"failed"}'"#,
            false,
            "bad thing",
        ),
        (
            r#"echo '{"type":"result","exit_code":8}'"#,
            false,
            "result exit Some(8)",
        ),
        (
            "echo noise\nexit 6",
            false,
            "no result record; process exit Some(6)",
        ),
        (
            "echo noise\nexit 75",
            true,
            "no result record; process exit Some(75)",
        ),
        (
            r#"echo '{"type":"result","exit_code":75,"error":"rate limit"}'; exit 75"#,
            true,
            "rate limit",
        ),
        (
            r#"echo '{"type":"result","text":"missing exit"}'"#,
            false,
            "result exit None",
        ),
    ] {
        let temp = TempDir::new().unwrap();
        let (spec, events) = prepare(temp.path());
        let worker = hermes(temp.path(), body);
        let result = worker.run(spec, events, CancellationToken::new()).await;
        assert_eq!(result.status, Status::Failed);
        let error = result.error.unwrap();
        assert_eq!(error.retryable, retryable);
        assert!(error.message.contains(message), "{}", error.message);
    }
}

#[tokio::test]
async fn hermes_timeout_kills_process_group_after_budget_headroom() {
    let temp = TempDir::new().unwrap();
    let (spec, events) = prepare(temp.path());
    let worker = hermes(temp.path(), CHILD_SCRIPT);
    let result = tokio::time::timeout(
        Duration::from_secs(4),
        worker.run(spec, events, CancellationToken::new()),
    )
    .await
    .unwrap();
    assert_eq!(result.status, Status::TimedOut);
    assert!(result.wall_ms >= 1060);
    assert_pid_gone(temp.path(), "child.pid");
    assert_pid_gone(temp.path(), "leader.pid");
}

#[tokio::test]
async fn defaults_are_five_seconds_and_pre_cancelled_workers_do_not_launch() {
    assert_eq!(
        SubprocessWorker::new("unused", vec![]).grace_period,
        Duration::from_secs(5)
    );
    assert_eq!(
        HermesWorker::new("unused", "test", 1).grace_period,
        Duration::from_secs(5)
    );
    let temp = TempDir::new().unwrap();
    let (spec, events) = prepare(temp.path());
    let token = CancellationToken::new();
    token.cancel();
    let external = subprocess(temp.path(), "touch started");
    assert_eq!(
        external
            .run(spec.clone(), events.clone(), token.clone())
            .await
            .status,
        Status::Cancelled
    );
    let hermes = hermes(temp.path(), "touch started");
    assert_eq!(
        hermes.run(spec, events, token).await.status,
        Status::Cancelled
    );
    assert!(!temp.path().join("started").exists());
}

async fn wait_file(path: &Path) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn interruption_preserves_result_and_returns_promptly() {
    for cancelled in [false, true] {
        let temp = TempDir::new().unwrap();
        let (spec, events) = prepare(temp.path());
        let mut fixture = good_result(&spec);
        fixture.files_written = vec!["output.txt".into()];
        fs::write(temp.path().join("fixture.json"), canonical_json(&fixture)).unwrap();
        let worker = subprocess(
            temp.path(),
            "trap 'cp fixture.json \"$3\"; exit 130' TERM\ntouch ready\nwhile :; do :; done",
        );
        let token = CancellationToken::new();
        let run = tokio::spawn({
            let token = token.clone();
            async move { worker.run(spec, events, token).await }
        });
        wait_file(&temp.path().join("ready")).await;
        let start = std::time::Instant::now();
        if cancelled {
            token.cancel();
        }
        let result = tokio::time::timeout(Duration::from_secs(4), run)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            result.status,
            if cancelled {
                Status::Cancelled
            } else {
                Status::TimedOut
            }
        );
        assert_eq!(result.usage, fixture.usage);
        assert_eq!(result.turns, 2);
        assert_eq!(result.files_written, fixture.files_written);
        assert_eq!(result.final_text, fixture.final_text);
        if cancelled {
            assert!(start.elapsed() < Duration::from_millis(450));
        }
    }
}

#[tokio::test]
async fn escaped_descendant_does_not_hold_result_hostage() {
    let temp = TempDir::new().unwrap();
    let (spec, events) = prepare(temp.path());
    let worker = hermes(
        temp.path(),
        r#"setsid sh -c 'echo $$ > escaped.pid; exec sleep 300' &
while [ ! -f escaped.pid ]; do :; done
echo '{"type":"result","exit_code":0,"text":"kept"}'"#,
    );
    let result = tokio::time::timeout(
        Duration::from_millis(1200),
        worker.run(spec, events, CancellationToken::new()),
    )
    .await;
    wait_file(&temp.path().join("escaped.pid")).await;
    // Clean up even when the old implementation fails the deadline assertion.
    let pid: i32 = fs::read_to_string(temp.path().join("escaped.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let _ = nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid),
        nix::sys::signal::Signal::SIGKILL,
    );
    let result = result.expect("stdout drain exceeded grace");
    assert_eq!(result.final_text.as_deref(), Some("kept"));
    assert_eq!(result.status, Status::Done);
}

#[tokio::test]
async fn hermes_interruption_keeps_usage_turns_files() {
    for cancelled in [true, false] {
        let temp = TempDir::new().unwrap();
        let (spec, events) = prepare(temp.path());
        let worker = hermes(
            temp.path(),
            r#"trap 'exit 130' TERM
echo '{"type":"result","exit_code":0,"text":"kept","turns":2,"files_written":["x"],"tokens":{"input":2,"output":3,"total":5}}'
touch ready
while :; do :; done"#,
        );
        let token = CancellationToken::new();
        let run = tokio::spawn({
            let token = token.clone();
            async move { worker.run(spec, events, token).await }
        });
        wait_file(&temp.path().join("ready")).await;
        if cancelled {
            token.cancel();
        }
        let r = tokio::time::timeout(Duration::from_secs(4), run)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            r.status,
            if cancelled {
                Status::Cancelled
            } else {
                Status::TimedOut
            }
        );
        assert_eq!((r.usage.total_tokens, r.turns), (5, 2));
        assert_eq!(r.files_written, vec![PathBuf::from("x")]);
        assert_eq!(r.final_text.as_deref(), Some("kept"));
    }
}

#[tokio::test]
async fn oversized_stdout_is_noise_and_fully_logged() {
    let temp = TempDir::new().unwrap();
    let (mut spec, events) = prepare(temp.path());
    spec.limits.wall_clock_secs = 10;
    let worker = hermes(
        temp.path(),
        r#"python3 -c 'print("{\"type\":\"result\",\"exit_code\":0,\"text\":\"" + "x" * (8*1024*1024) + "\"}")'"#,
    );
    let result = worker
        .run(spec, events.clone(), CancellationToken::new())
        .await;
    assert_eq!(result.status, Status::Failed);
    assert!(
        fs::metadata(events.parent().unwrap().join("worker.log"))
            .unwrap()
            .len()
            > 8 * 1024 * 1024
    );
}

#[tokio::test]
async fn drop_supervisor_kills_leader_and_grandchild() {
    use nix::{
        sys::{
            prctl::set_child_subreaper,
            signal::{Signal, kill},
            wait::{WaitPidFlag, waitpid},
        },
        unistd::Pid,
    };
    // Adopt orphaned test descendants so this test can reap them even under a non-reaping PID 1.
    set_child_subreaper(true).unwrap();
    let temp = TempDir::new().unwrap();
    let mut spec = spec(temp.path());
    spec.limits.wall_clock_secs = 300;
    let worker = subprocess(temp.path(), CHILD_SCRIPT);
    let run = tokio::spawn(hsk_super::run_all(
        hsk_super::RunConfig {
            run_id: "drop".into(),
            out_dir: temp.path().join("run"),
            concurrency: 1,
            max_attempts: 1,
            run_deadline_secs: None,
        },
        vec![spec],
        std::sync::Arc::new(worker),
        CancellationToken::new(),
    ));
    wait_file(&temp.path().join("leader.pid")).await;
    run.abort();
    let _ = run.await;
    let kid: i32 = fs::read_to_string(temp.path().join("child.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let leader: i32 = fs::read_to_string(temp.path().join("leader.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let _ = waitpid(Pid::from_raw(kid), Some(WaitPidFlag::WNOHANG));
            if kill(Pid::from_raw(kid), None).is_err() && kill(Pid::from_raw(leader), None).is_err()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let _ = kill(Pid::from_raw(kid), Signal::SIGKILL);
    let _ = waitpid(Pid::from_raw(kid), None);
    assert!(ended.is_ok(), "dropped supervisor left a child alive");
}

#[tokio::test]
async fn stdin_stays_open_until_supervisor_is_dropped() {
    let temp = TempDir::new().unwrap();
    let (mut spec, events) = prepare(temp.path());
    spec.limits.wall_clock_secs = 300;
    let worker = subprocess(
        temp.path(),
        r#"exec 3<&0
setsid sh -c 'echo $$ > eof.pid; echo ready > ready; cat >/dev/null; echo eof > eof' <&3 3<&- &
exec 3<&-
wait"#,
    );
    let run = tokio::spawn(async move { worker.run(spec, events, CancellationToken::new()).await });
    wait_file(&temp.path().join("ready")).await;
    // Let the cooperating reader report an incorrectly pre-closed stdin before dropping.
    let early = tokio::time::timeout(
        Duration::from_millis(100),
        wait_file(&temp.path().join("eof")),
    )
    .await
    .is_ok();
    run.abort();
    let _ = run.await;
    wait_file(&temp.path().join("eof")).await;
    assert!(
        !early,
        "stdin was already closed while the supervisor owned the worker"
    );
}

#[tokio::test]
async fn receipts_record_child_pid_and_kernel_hostname() {
    for use_hermes in [false, true] {
        let temp = TempDir::new().unwrap();
        let (spec, _) = prepare(temp.path());
        let worker: std::sync::Arc<dyn Worker> = if use_hermes {
            std::sync::Arc::new(hermes(
                temp.path(),
                r#"echo $$ > receipt.pid
echo '{"type":"result","exit_code":0,"text":"done"}'"#,
            ))
        } else {
            std::sync::Arc::new(subprocess(
                temp.path(),
                "echo $$ > receipt.pid\ncp fixture.json \"$3\"",
            ))
        };
        let cfg = hsk_super::RunConfig {
            run_id: "pid".into(),
            out_dir: temp.path().join("run"),
            concurrency: 1,
            max_attempts: 1,
            run_deadline_secs: None,
        };
        let summary = hsk_super::run_all(cfg, vec![spec], worker, CancellationToken::new()).await;
        assert_eq!(summary.done, 1);
        let receipt: Receipt = serde_json::from_slice(
            &fs::read(temp.path().join("run/tasks/script-task/receipt.json")).unwrap(),
        )
        .unwrap();
        let pid: u32 = fs::read_to_string(temp.path().join("receipt.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(receipt.worker.pid, pid);
        assert_ne!(pid, std::process::id());
        assert_eq!(
            receipt.worker.host,
            fs::read_to_string("/proc/sys/kernel/hostname")
                .unwrap()
                .trim()
        );
    }
}

#[tokio::test]
async fn hermes_observed_model_from_init() {
    let root = TempDir::new().unwrap();
    let (spec, events) = prepare(root.path());
    let bin = script(
        root.path(),
        r#"printf '%s\n' '{"type":"system","subtype":"init","model":"observed/model"}' '{"type":"system","subtype":"init","model":"observed/model"}' '{"type":"result","exit_code":0,"text":"done"}'"#,
    );
    let result = HermesWorker::new(bin, "test", 1)
        .run(spec, events, CancellationToken::new())
        .await;
    assert_eq!(
        serde_json::to_value(result).unwrap()["served_models"],
        serde_json::json!(["observed/model"])
    );
}
