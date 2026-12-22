#![forbid(unsafe_code)]

use hsk_mock::{MockConfig, MockServer};
use hsk_types::{LedgerEntry, Receipt, Status, TaskResult, TaskSpec};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Output, Stdio},
    sync::OnceLock,
    time::Duration,
};
use tokio::process::Command;

fn hsk() -> Command {
    Command::new(env!("CARGO_BIN_EXE_hsk"))
}

// Cargo exposes only this package's binaries. Build the two external executables once,
// using the exact target directory containing the test binary (also works in --release).
fn helpers() -> &'static (PathBuf, PathBuf) {
    static BINS: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();
    BINS.get_or_init(|| {
        let profile = Path::new(env!("CARGO_BIN_EXE_hsk")).parent().unwrap();
        let target = profile.parent().unwrap();
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut command = std::process::Command::new(env!("CARGO"));
        command
            .current_dir(root)
            .args([
                "build",
                "-p",
                "hsk-leaf",
                "-p",
                "hsk-mock",
                "--bins",
                "--target-dir",
            ])
            .arg(target);
        if profile.file_name().unwrap() == "release" {
            command.arg("--release");
        }
        let status = command.status().unwrap();
        assert!(status.success(), "helper build exit {status}");
        (profile.join("hsk-leaf"), profile.join("hsk-mock"))
    })
}

fn spec(root: &Path, id: &str, url: &str) -> TaskSpec {
    let workdir = root.join(format!("work-{id}"));
    fs::create_dir_all(&workdir).unwrap();
    serde_json::from_value(json!({
        "id":id,"prompt":"synthetic test", "workdir":workdir,
        "policy":{"name":"test","system_prompt":"synthetic policy"},
        "route":{"base_url":url,"model":"mock"}, "limits":{"max_turns":3,"wall_clock_secs":30},
        "tools":["write_file","read_file"],"result_file":"answer.txt"
    }))
    .unwrap()
}

fn tasks(root: &Path, specs: &[TaskSpec]) -> PathBuf {
    let dir = root.join("specs");
    fs::create_dir(&dir).unwrap();
    for (index, spec) in specs.iter().enumerate() {
        if index % 2 == 0 {
            fs::write(
                dir.join(format!("{}.json", spec.id)),
                serde_json::to_vec(spec).unwrap(),
            )
            .unwrap();
        } else {
            fs::write(
                dir.join(format!("{}.toml", spec.id)),
                toml::to_string(spec).unwrap(),
            )
            .unwrap();
        }
    }
    fs::write(dir.join("ignored.txt"), "not a task").unwrap();
    dir
}

async fn output(command: &mut Command) -> Output {
    command.kill_on_drop(true);
    tokio::time::timeout(Duration::from_secs(90), command.output())
        .await
        .unwrap()
        .unwrap()
}

fn success(result: &Output) {
    assert!(
        result.status.success(),
        "exit {}\nstdout: {}\nstderr: {}",
        result.status,
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

fn result(out: &Path, id: &str) -> TaskResult {
    serde_json::from_slice(&fs::read(out.join("tasks").join(id).join("result.json")).unwrap())
        .unwrap()
}

fn accounting(out: &Path, ids: &[&str]) {
    for id in ids {
        let receipt: Receipt = serde_json::from_slice(
            &fs::read(out.join("tasks").join(id).join("receipt.json")).unwrap(),
        )
        .unwrap();
        let result = result(out, id);
        assert_eq!(receipt.status, result.status);
        assert_eq!(receipt.served_models, result.served_models);
        assert_eq!(receipt.task_id, *id);
        assert_eq!(
            receipt.result_sha256,
            hsk_types::sha256_hex(hsk_types::canonical_json(&result).as_bytes())
        );
    }
    let ledger = fs::read_to_string(out.join("run.jsonl")).unwrap();
    let entries: Vec<LedgerEntry> = ledger
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(matches!(
        entries.last(),
        Some(LedgerEntry::RunFinished { .. })
    ));
}

#[tokio::test]
async fn run_both_modes_and_status_with_mixed_formats_and_routes() {
    let (leaf, _) = helpers();
    let first = MockServer::start(MockConfig::default()).await.unwrap();
    let second = MockServer::start(MockConfig {
        default_answer: "second route".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    for mode in ["inproc", "subprocess"] {
        let temp = tempfile::tempdir().unwrap();
        let specs = [
            spec(temp.path(), "one", first.base_url()),
            spec(temp.path(), "two", second.base_url()),
        ];
        let dir = tasks(temp.path(), &specs);
        let out = temp.path().join("out");
        success(
            &output(
                hsk()
                    .args([
                        "run",
                        "--mode",
                        mode,
                        "--concurrency",
                        "2",
                        "--max-attempts",
                        "2",
                        "--run-id",
                        "integration",
                        "--tasks",
                    ])
                    .arg(dir)
                    .arg("--out")
                    .arg(&out)
                    .arg("--leaf-bin")
                    .arg(leaf),
            )
            .await,
        );
        accounting(&out, &["one", "two"]);
        assert_eq!(result(&out, "one").status, Status::Done);
        assert_eq!(
            result(&out, "two").final_text.as_deref(),
            Some("second route")
        );
        let table = output(hsk().arg("status").arg(&out)).await;
        success(&table);
        assert!(String::from_utf8_lossy(&table.stdout).contains("DONE"));
        let machine = output(hsk().arg("status").arg(&out).arg("--json")).await;
        success(&machine);
        let summary: Value = serde_json::from_slice(&machine.stdout).unwrap();
        assert_eq!(summary["done"], 2);
        assert_eq!(summary["run_id"], "integration");
        assert_eq!(summary["finished"], true);
    }
}

#[tokio::test]
async fn failed_task_does_not_lose_other_results_and_jsonl_is_supported() {
    let (leaf, _) = helpers();
    let mock = MockServer::start(MockConfig::default()).await.unwrap();
    for mode in ["inproc", "subprocess"] {
        let temp = tempfile::tempdir().unwrap();
        let good = spec(temp.path(), "good", mock.base_url());
        let mut bad = spec(temp.path(), "bad", mock.base_url());
        fs::create_dir(bad.workdir.join("directory")).unwrap();
        bad.result_file = Some("directory".into()); // valid spec, invalid output target
        let file = temp.path().join("tasks.jsonl");
        fs::write(
            &file,
            format!(
                "{}\n\n{}\n",
                serde_json::to_string(&good).unwrap(),
                serde_json::to_string(&bad).unwrap()
            ),
        )
        .unwrap();
        let out = temp.path().join("out");
        let run = output(
            hsk()
                .args(["run", "--mode", mode, "--concurrency", "2", "--tasks"])
                .arg(file)
                .arg("--out")
                .arg(&out)
                .arg("--leaf-bin")
                .arg(leaf),
        )
        .await;
        assert_eq!(run.status.code(), Some(1));
        assert_eq!(result(&out, "good").status, Status::Done);
        assert_eq!(result(&out, "bad").status, Status::Failed);
        accounting(&out, &["good", "bad"]);
    }
}

#[tokio::test]
async fn signals_cancel_running_and_queued_tasks_in_both_modes() {
    let (leaf, _) = helpers();
    for mode in ["inproc", "subprocess"] {
        for signal in [
            nix::sys::signal::Signal::SIGINT,
            nix::sys::signal::Signal::SIGTERM,
        ] {
            let mock = MockServer::start(MockConfig {
                latency_ms: 20_000,
                ..Default::default()
            })
            .await
            .unwrap();
            let temp = tempfile::tempdir().unwrap();
            let dir = tasks(
                temp.path(),
                &[
                    spec(temp.path(), "running", mock.base_url()),
                    spec(temp.path(), "queued", mock.base_url()),
                ],
            );
            let out = temp.path().join("out");
            let mut child = hsk()
                .args(["run", "--mode", mode, "--concurrency", "1", "--tasks"])
                .arg(dir)
                .arg("--out")
                .arg(&out)
                .arg("--leaf-bin")
                .arg(leaf)
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            tokio::time::timeout(Duration::from_secs(10), async {
                while mock.stats().requests_total == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(child.id().unwrap() as i32),
                signal,
            )
            .unwrap();
            let status = tokio::time::timeout(Duration::from_secs(12), child.wait())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(status.code(), Some(130));
            for id in ["running", "queued"] {
                assert_eq!(result(&out, id).status, Status::Cancelled);
            }
            accounting(&out, &["running", "queued"]);
        }
    }
}

#[tokio::test]
async fn deadline_produces_finished_accounting() {
    let temp = tempfile::tempdir().unwrap();
    let mock = MockServer::start(MockConfig {
        latency_ms: 2000,
        ..Default::default()
    })
    .await
    .unwrap();
    let dir = tasks(temp.path(), &[spec(temp.path(), "one", mock.base_url())]);
    let out = temp.path().join("out");
    let run = output(
        hsk()
            .args(["run", "--deadline", "0", "--tasks"])
            .arg(dir)
            .arg("--out")
            .arg(&out),
    )
    .await;
    assert_eq!(run.status.code(), Some(1));
    assert_eq!(result(&out, "one").status, Status::Cancelled);
    accounting(&out, &["one"]);
    assert_eq!(mock.stats().requests_total, 0);
}

#[tokio::test]
async fn hermes_uses_fake_script_profile_overrides_and_per_task_turn_limit() {
    let temp = tempfile::tempdir().unwrap();
    let fake = temp.path().join("fake-hermes");
    fs::write(&fake, r##"#!/bin/sh
printf '%s\n' "$@" > argv.txt
pwd > cwd.txt
echo 'startup noise'
echo '{"type":"result","exit_code":0,"text":"fake answer","tokens":{"input":2,"output":3,"total":5}}'
"##).unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
    let mock = MockServer::start(MockConfig::default()).await.unwrap();
    let mut one = spec(temp.path(), "one", mock.base_url());
    one.limits.max_turns = 7;
    let dir = tasks(temp.path(), &[one.clone()]);
    let out = temp.path().join("out");
    success(
        &output(
            hsk()
                .args([
                    "hermes",
                    "--profile",
                    "synthetic",
                    "--provider",
                    "test-provider",
                    "--model",
                    "mock",
                    "--hermes-bin",
                ])
                .arg(fake)
                .arg("--tasks")
                .arg(dir)
                .arg("--out")
                .arg(&out),
        )
        .await,
    );
    assert_eq!(
        result(&out, "one").final_text.as_deref(),
        Some("fake answer")
    );
    assert_eq!(result(&out, "one").usage.total_tokens, 5);
    let argv = fs::read_to_string(one.workdir.join("argv.txt")).unwrap();
    assert!(argv.starts_with("-p\nsynthetic\nchat\n--format\nstream-json\n--source\ntool\n--max-turns\n7\n--run-budget\n30\n--provider\ntest-provider\n-m\nmock\n--query-file\n"), "{argv}");
    assert_eq!(
        fs::read_to_string(one.workdir.join("cwd.txt"))
            .unwrap()
            .trim(),
        one.workdir.to_str().unwrap()
    );
    accounting(&out, &["one"]);
}

#[tokio::test]
async fn profiles_excludes_shadowed_default_and_dot_directories() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("config.yaml"), "model: home-model\n").unwrap();
    for name in ["default", ".locks", "named"] {
        let directory = temp.path().join("profiles").join(name);
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("config.yaml"), "model: named-model\n").unwrap();
    }
    fs::create_dir_all(temp.path().join("profiles/.deleted")).unwrap();
    let isolated = tempfile::tempdir().unwrap();
    let policy = isolated.path().join(".config/hsk");
    fs::create_dir_all(&policy).unwrap();
    fs::write(
        policy.join("tui.toml"),
        "[sources]\nprivate_prefixes = ['legal', 'example-person', '00-x-000', 'sealed']\n",
    )
    .unwrap();
    for name in [
        "legal-fixture",
        "EXAMPLE-PERSON-fixture",
        "00-x-000-fixture",
        "sealed-one",
    ] {
        let dir = temp.path().join("profiles").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.yaml"), "[ invalid private yaml").unwrap();
    }
    let table = output(
        hsk()
            .env("HOME", isolated.path())
            .arg("profiles")
            .arg("--home")
            .arg(temp.path()),
    )
    .await;
    success(&table);
    let table_text = String::from_utf8_lossy(&table.stdout);
    assert_eq!(
        table_text
            .lines()
            .filter(|line| line.starts_with("default\t"))
            .count(),
        1
    );
    assert!(table_text.contains("default\thome-model\t"));
    assert!(table_text.contains("Skipped: default (shadowed by the home\\'s own default profile)"));
    let machine = output(
        hsk()
            .env("HOME", isolated.path())
            .args(["profiles", "--json", "--home"])
            .arg(temp.path()),
    )
    .await;
    success(&machine);
    for stream in [&machine.stdout, &machine.stderr] {
        let text = String::from_utf8_lossy(stream).to_ascii_lowercase();
        for private in [
            "legal-fixture",
            "example-person-fixture",
            "00-x-000-fixture",
            "sealed-one",
        ] {
            assert!(!text.contains(private));
        }
    }
    let value: Value = serde_json::from_slice(&machine.stdout).unwrap();
    let names: Vec<_> = value["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["profile"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["default", "named"]);
    assert_eq!(value["skipped"], json!(["default"]));
    assert_eq!(
        value["skipped_reasons"]["default"],
        "shadowed by the home's own default profile"
    );
    for result in [&table, &machine] {
        for bytes in [&result.stdout, &result.stderr] {
            let text = String::from_utf8_lossy(bytes);
            assert!(!text.contains(".deleted"));
            assert!(!text.contains(".locks"));
        }
    }
}

#[tokio::test]
async fn profiles_allowlist_json_table_and_home_resolution() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir_all(temp.path().join("profiles/named")).unwrap();
    fs::create_dir_all(temp.path().join("profiles/skipped")).unwrap();
    fs::write(
        temp.path().join("config.yaml"),
        "model: legacy-model\napi_key: FIXTURE_SECRET_MUST_NOT_LEAK\n",
    )
    .unwrap();
    fs::write(temp.path().join("profiles/named/config.yaml"), "model: {default: chosen, provider: test, api_key: FIXTURE_SECRET_MUST_NOT_LEAK}\nfallback_providers: [{provider: backup, model: smaller, api_key: FIXTURE_SECRET_MUST_NOT_LEAK}]\nagent: {max_turns: 9}\ndelegation: {max_concurrent_children: 2, routes: {one: {model: small, api_key: FIXTURE_SECRET_MUST_NOT_LEAK}}}\nmemory: {provider: local}\n").unwrap();
    let table = output(hsk().arg("profiles").arg("--home").arg(temp.path())).await;
    success(&table);
    let table_text = String::from_utf8_lossy(&table.stdout);
    assert!(table_text.contains("Skipped: skipped"));
    assert!(table_text.contains("backup/smaller"));
    let machine = output(
        hsk()
            .args(["profiles", "--json"])
            .env("HERMES_HOME", temp.path()),
    )
    .await;
    success(&machine);
    let value: Value = serde_json::from_slice(&machine.stdout).unwrap();
    assert_eq!(value["profiles"].as_array().unwrap().len(), 2);
    assert_eq!(value["profiles"][1]["delegation_routes"], 1);
    assert_eq!(value["profiles"][1]["delegation_children_limit"], 2);
    assert_eq!(value["skipped"], json!(["skipped"]));
    assert_eq!(
        value["skipped_reasons"]["skipped"],
        "config.yaml is missing"
    );
    assert!(table_text.contains("config.yaml is missing"));
    for output in [&table, &machine] {
        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!all.contains("FIXTURE_SECRET_MUST_NOT_LEAK"));
        assert!(!all.contains("api_key"));
        assert!(!all.contains("base_url"));
    }
    let home = temp.path().join("fallback-home");
    fs::create_dir_all(home.join(".hermes")).unwrap();
    fs::write(home.join(".hermes/config.yaml"), "model: fallback-home\n").unwrap();
    success(
        &output(
            hsk()
                .arg("profiles")
                .env_remove("HERMES_HOME")
                .env("HOME", &home),
        )
        .await,
    );
    fs::write(
        temp.path().join("profiles/named/config.yaml"),
        "model: [FIXTURE_SECRET_MUST_NOT_LEAK",
    )
    .unwrap();
    let invalid = output(
        hsk()
            .arg("profiles")
            .arg("--home")
            .arg(temp.path())
            .arg("--json"),
    )
    .await;
    assert_eq!(invalid.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&invalid.stdout).contains("FIXTURE_SECRET_MUST_NOT_LEAK"));
}

#[tokio::test]
async fn bench_twenty_tasks_each_mode_has_complete_measurements() {
    let (leaf, mock) = helpers();
    for mode in ["inproc", "subprocess"] {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("result.json");
        let run = output(
            hsk()
                .args([
                    "bench",
                    "--tasks",
                    "20",
                    "--concurrency",
                    "20",
                    "--mode",
                    mode,
                    "--latency-ms",
                    "200",
                    "--turns",
                    "3",
                    "--mock-bin",
                ])
                .arg(mock)
                .arg("--leaf-bin")
                .arg(leaf)
                .arg("--out")
                .arg(&file),
        )
        .await;
        success(&run);
        let value: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
        assert_eq!(value["success"], true);
        assert_eq!(value["receipts_verified"], 20);
        assert_eq!(value["total_model_requests"], 60);
        assert_eq!(
            value["open_file_limit"]["soft_after"],
            value["open_file_limit"]["hard"]
        );
        for field in [
            "wall_ms",
            "tasks_per_sec",
            "kernel_peak_rss_kib",
            "mock_peak_rss_kib",
            "thread_count_at_peak",
            "cpu_count",
        ] {
            assert!(value[field].as_f64().unwrap() > 0.0, "{field}: {value}");
        }
        if mode == "subprocess" {
            // The first sample may precede the stdin watcher's startup.
            assert!(matches!(
                value["sampled_child_threads"].as_u64(),
                Some(1 | 2)
            ));
            assert!(value["largest_child_rss_kib"].as_u64().unwrap() > 0);
            assert!(value["children_peak_summed_rss_kib"].as_u64().unwrap() > 0);
        } else {
            assert!(value["largest_child_rss_kib"].is_null());
        }
    }
}

#[tokio::test]
async fn retryable_failure_is_retried_and_attempt_result_is_retained() {
    let temp = tempfile::tempdir().unwrap();
    let mock = MockServer::start(MockConfig {
        status_sequence: vec![500, 500, 500, 200],
        ..Default::default()
    })
    .await
    .unwrap();
    let dir = tasks(temp.path(), &[spec(temp.path(), "one", mock.base_url())]);
    let out = temp.path().join("out");
    success(
        &output(
            hsk()
                .args(["run", "--max-attempts", "2", "--tasks"])
                .arg(dir)
                .arg("--out")
                .arg(&out),
        )
        .await,
    );
    assert!(out.join("tasks/one/result.attempt-1.json").is_file());
    assert_eq!(mock.stats().requests_total, 4);
    accounting(&out, &["one"]);
}

#[tokio::test]
async fn missing_route_key_refuses_dispatch() {
    let temp = tempfile::tempdir().unwrap();
    let mock = MockServer::start(MockConfig::default()).await.unwrap();
    let good = spec(temp.path(), "good", mock.base_url());
    let mut bad = spec(temp.path(), "bad", mock.base_url());
    bad.route.api_key_env = Some("HSK_TEST_MISSING_CREDENTIAL".into());
    let dir = tasks(temp.path(), &[good, bad]);
    let out = temp.path().join("out");
    let run = output(
        hsk()
            .args(["run", "--tasks"])
            .arg(dir)
            .arg("--out")
            .arg(&out)
            .env_remove("HSK_TEST_MISSING_CREDENTIAL"),
    )
    .await;
    assert_eq!(run.status.code(), Some(1));
    assert!(!out.exists());
    assert_eq!(mock.stats().requests_total, 0);
    assert!(String::from_utf8_lossy(&run.stderr).contains("catalog unavailable"));
}

#[tokio::test]
async fn benchmark_failure_writes_diagnostics_and_reaps_mock() {
    let (_, mock) = helpers();
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("failed.json");
    let run = output(
        hsk()
            .args([
                "bench",
                "--tasks",
                "2",
                "--concurrency",
                "2",
                "--mode",
                "subprocess",
                "--latency-ms",
                "0",
                "--turns",
                "1",
                "--mock-bin",
            ])
            .arg(mock)
            .arg("--leaf-bin")
            .arg(temp.path().join("missing-leaf"))
            .arg("--out")
            .arg(&file),
    )
    .await;
    assert_eq!(run.status.code(), Some(1));
    let value: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    assert_eq!(value["success"], false);
    assert_eq!(value["failures"].as_array().unwrap().len(), 2);
    assert_eq!(value["summary"]["finished"], true);
}

#[tokio::test]
async fn supervisor_death_cancels_all_subprocess_leaves() {
    use nix::{
        errno::Errno,
        sys::{
            prctl::set_child_subreaper,
            signal::{Signal, kill},
            wait::{WaitPidFlag, WaitStatus, waitpid},
        },
        unistd::Pid,
    };
    // Isolate the process-wide subreaper setting from every other CLI test.
    const HELPER: &str = "HSK_PARENT_DEATH_TEST_HELPER";
    let (leaf, _) = helpers();
    if std::env::var_os(HELPER).is_none() {
        success(
            &output(
                Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "supervisor_death_cancels_all_subprocess_leaves",
                        "--nocapture",
                    ])
                    .env(HELPER, "1"),
            )
            .await,
        );
        return;
    }
    set_child_subreaper(true).unwrap();
    for signal in [Signal::SIGKILL, Signal::SIGHUP, Signal::SIGQUIT] {
        let mock = MockServer::start(MockConfig {
            latency_ms: 10_000,
            ..Default::default()
        })
        .await
        .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let ids = ["one", "two", "three"];
        let specs: Vec<_> = ids
            .iter()
            .map(|id| spec(temp.path(), id, mock.base_url()))
            .collect();
        let dir = tasks(temp.path(), &specs);
        let out = temp.path().join("out");
        let mut child = hsk()
            .args([
                "run",
                "--mode",
                "subprocess",
                "--concurrency",
                "3",
                "--tasks",
            ])
            .arg(dir)
            .arg("--out")
            .arg(&out)
            .arg("--leaf-bin")
            .arg(leaf)
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let ready = tokio::time::timeout(Duration::from_secs(5), async {
            while mock.stats().requests_total < ids.len() as u64 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        let pids: Vec<_> = ids
            .iter()
            .filter_map(|id| {
                let bytes = fs::read(out.join("tasks").join(id).join("worker-info.json")).ok()?;
                let info: hsk_types::WorkerInfo = serde_json::from_slice(&bytes).ok()?;
                Some(Pid::from_raw(info.pid as i32))
            })
            .collect();
        let live = pids.len() == ids.len() && pids.iter().all(|pid| kill(*pid, None).is_ok());
        let mut remaining = pids.clone();
        let mut reaped_codes = Vec::new();
        let ended = if ready.is_ok() && live {
            kill(Pid::from_raw(child.id().unwrap() as i32), signal).unwrap();
            // One deadline includes hsk exit and every leaf disappearing, not 3s per leaf.
            tokio::time::timeout(Duration::from_secs(3), async {
                let status = child.wait().await.unwrap();
                while !remaining.is_empty() {
                    remaining.retain(|pid| {
                        // SIGKILL orphans are adopted here; HUP/QUIT are reaped by hsk.
                        match waitpid(*pid, Some(WaitPidFlag::WNOHANG)) {
                            Ok(WaitStatus::Exited(_, code)) => {
                                reaped_codes.push(code);
                                false
                            }
                            Ok(WaitStatus::Signaled(_, sig, _)) => {
                                reaped_codes.push(128 + sig as i32);
                                false
                            }
                            Err(Errno::ECHILD) => kill(*pid, None) != Err(Errno::ESRCH),
                            _ => true,
                        }
                    });
                    if !remaining.is_empty() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }
                status
            })
            .await
            .ok()
        } else {
            None
        };
        // Clean up even when readiness or the three-second requirement fails.
        if ended.is_none() {
            let _ = child.kill().await;
            let _ = child.wait().await;
            for pid in &remaining {
                let _ = kill(*pid, Signal::SIGKILL);
                let _ = waitpid(*pid, None);
            }
        }
        assert!(
            ready.is_ok() && live,
            "three live leaves never reached the mock"
        );
        let status = ended.expect("leaves did not exit within three seconds");
        for pid in pids {
            assert_eq!(kill(pid, None), Err(Errno::ESRCH));
        }
        for id in ids {
            let result = result(&out, id);
            assert_eq!(result.status, Status::Cancelled);
            assert_eq!(result.turns, 1);
        }
        if signal == Signal::SIGKILL {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(status.signal(), Some(Signal::SIGKILL as i32));
            assert_eq!(reaped_codes, vec![130; ids.len()]);
            let ledger = fs::read_to_string(out.join("run.jsonl")).unwrap();
            assert!(!ledger.contains("run_finished"));
        } else {
            assert_eq!(status.code(), Some(130));
            accounting(&out, &ids);
        }
    }
}

#[tokio::test]
async fn hermes_help_explains_sigkill_limitation() {
    let help = output(hsk().args(["hermes", "--help"])).await;
    success(&help);
    let text = String::from_utf8(help.stdout).unwrap();
    for phrase in [
        "do not watch stdin",
        "SIGKILL",
        "keep running",
        "tmux",
        "systemd scope",
        "stop the scope",
    ] {
        assert!(text.contains(phrase), "missing {phrase}: {text}");
    }
}

#[tokio::test]
async fn three_node_dag_both_modes_preserves_specs_and_orders_starts() {
    let (leaf, _) = helpers();
    let mock = MockServer::start(MockConfig {
        default_answer: "dependency answer".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    for mode in ["inproc", "subprocess"] {
        let temp = tempfile::tempdir().unwrap();
        let mut specs = Vec::new();
        for (id, deps) in [("A", vec![]), ("B", vec!["A"]), ("C", vec!["A", "B"])] {
            let mut value = serde_json::to_value(spec(temp.path(), id, mock.base_url())).unwrap();
            value["depends_on"] = json!(deps);
            specs.push(serde_json::from_value(value).unwrap());
        }
        let dir = tasks(temp.path(), &specs);
        let out = temp.path().join("out");
        success(
            &output(
                hsk()
                    .args(["run", "--mode", mode, "--concurrency", "4", "--tasks"])
                    .arg(dir)
                    .arg("--out")
                    .arg(&out)
                    .arg("--leaf-bin")
                    .arg(leaf),
            )
            .await,
        );
        accounting(&out, &["A", "B", "C"]);
        let ledger = fs::read_to_string(out.join("run.jsonl")).unwrap();
        let lifecycle: Vec<_> = ledger
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|v| v["type"] == "task_started" || v["type"] == "task_finished")
            .map(|v| {
                (
                    v["type"].as_str().unwrap().to_owned(),
                    v["task_id"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        assert_eq!(
            lifecycle,
            ["A", "B", "C"]
                .into_iter()
                .flat_map(|id| [
                    ("task_started".into(), id.into()),
                    ("task_finished".into(), id.into())
                ])
                .collect::<Vec<_>>()
        );
        let effective = fs::read_to_string(out.join("tasks/C/prompt.effective.txt")).unwrap();
        let token = effective
            .split_once("token=")
            .unwrap()
            .1
            .split_once(">>>")
            .unwrap()
            .0;
        assert_eq!(
            effective,
            format!(
                "synthetic test\n\n{}\n\n<<<hsk-dep id=A token={token}>>>\nchecks=unchecked clipped=false\ndependency answer\n\nFile: answer.txt\n[same as answer]\n<<<end token={token}>>>\n\n<<<hsk-dep id=B token={token}>>>\nchecks=unchecked clipped=false\ndependency answer\n\nFile: answer.txt\n[same as answer]\n<<<end token={token}>>>",
                hsk_super::DEPENDENCY_GUIDANCE
            )
        );
        for s in &specs {
            let saved = fs::read(out.join("tasks").join(&s.id).join("spec.json")).unwrap();
            let receipt: Receipt = serde_json::from_slice(
                &fs::read(out.join("tasks").join(&s.id).join("receipt.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(receipt.spec_sha256, hsk_types::sha256_hex(&saved));
            assert_eq!(
                serde_json::from_slice::<TaskSpec>(&saved).unwrap().prompt,
                s.prompt
            );
        }
        if mode == "subprocess" {
            let executed: TaskSpec =
                serde_json::from_slice(&fs::read(out.join("tasks/C/spec.effective.json")).unwrap())
                    .unwrap();
            assert_eq!(executed.prompt, effective);
        }
    }
}

#[tokio::test]
async fn status_reports_live_blocked_tasks_in_table_and_json() {
    let temp = tempfile::tempdir().unwrap();
    let mock = MockServer::start(MockConfig {
        latency_ms: 20_000,
        ..Default::default()
    })
    .await
    .unwrap();
    let a = spec(temp.path(), "A", mock.base_url());
    let mut b = serde_json::to_value(spec(temp.path(), "B", mock.base_url())).unwrap();
    b["depends_on"] = json!(["A"]);
    let dir = tasks(temp.path(), &[a, serde_json::from_value(b).unwrap()]);
    let out = temp.path().join("out");
    let mut child = hsk()
        .args(["run", "--concurrency", "1", "--tasks"])
        .arg(dir)
        .arg("--out")
        .arg(&out)
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while mock.stats().requests_total == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let table = output(hsk().arg("status").arg(&out)).await;
    let machine = output(hsk().arg("status").arg(&out).arg("--json")).await;
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(child.id().unwrap() as i32),
        nix::sys::signal::Signal::SIGTERM,
    )
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .unwrap()
        .unwrap();
    success(&table);
    success(&machine);
    let text = String::from_utf8(table.stdout).unwrap();
    let mut lines = text.lines();
    let column = lines
        .next()
        .unwrap()
        .split('\t')
        .position(|s| s == "BLOCKED")
        .unwrap();
    assert_eq!(lines.next().unwrap().split('\t').nth(column), Some("1"));
    assert_eq!(
        serde_json::from_slice::<Value>(&machine.stdout).unwrap()["blocked"],
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tui_dispatch_detaches_actual_two_node_dag_and_runs_source_sees_done() {
    helpers();
    let temp = tempfile::tempdir().unwrap();
    let mock = MockServer::start(MockConfig {
        latency_ms: 100,
        ..Default::default()
    })
    .await
    .unwrap();
    let mut a = spec(temp.path(), "first", mock.base_url());
    a.route.api_key_env = Some("HSK_STYLE2_CHILD_KEY".into());
    let mut b = spec(temp.path(), "second", mock.base_url());
    b.depends_on = vec!["first".into()];
    b.route.api_key_env = a.route.api_key_env.clone();
    let root = temp.path().join("runs");
    let launch = hsk_tui::dispatch::dispatch(
        Path::new(env!("CARGO_BIN_EXE_hsk")),
        &root,
        &[a, b],
        &hsk_tui::dispatch::Target::Leaf,
        2,
        1000,
        &hsk_tui::dispatch::DetachedLauncher {
            environment: hsk_sources::Environment(
                [("HSK_STYLE2_CHILD_KEY".into(), "synthetic-child-key".into())].into(),
            ),
        },
        &hsk_sources::FakeHttpGet::new([
            Ok(br#"{"data":[{"id":"mock"}]}"#.to_vec()),
            Ok(br#"{"data":[]}"#.to_vec()),
        ]),
        &hsk_sources::SourcesConfig {
            router_url: mock.base_url().into(),
            router_key_env: "HSK_STYLE2_CHILD_KEY".into(),
            ..Default::default()
        },
        true,
    )
    .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(pidfile) = fs::read_to_string(launch.run_dir.join("supervisor.pid"))
                && let Some((pid, start)) = hsk_sources::runs::supervisor_identity(&pidfile)
            {
                assert!(hsk_sources::runs::ProcessLiveness::is_alive(
                    &hsk_sources::runs::ProcLiveness,
                    pid,
                    start
                ));
                let pid = nix::unistd::Pid::from_raw(pid as i32);
                assert_eq!(
                    nix::unistd::getsid(Some(pid)).unwrap(),
                    pid,
                    "supervisor must own a new session"
                );
                assert_eq!(
                    fs::read_link(format!("/proc/{}/fd/0", pid.as_raw())).unwrap(),
                    Path::new("/dev/null")
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let mut reader = hsk_sources::runs::RunsReader::new(&root);
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let snapshot = reader.refresh(&hsk_sources::runs::ProcLiveness, 2000);
            if snapshot
                .items
                .iter()
                .filter(|i| {
                    i.source == hsk_sources::SourceKind::HskTask
                        && i.state == hsk_sources::ItemState::Done
                })
                .count()
                == 2
                // Task results precede the supervisor's final ledger append.
                && hsk_super::summarize(&launch.run_dir).finished
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(result(&launch.run_dir, "first").status, Status::Done);
    assert_eq!(result(&launch.run_dir, "second").status, Status::Done);
    let effective =
        fs::read_to_string(launch.run_dir.join("tasks/second/prompt.effective.txt")).unwrap();
    assert!(
        effective.contains("<<<hsk-dep id=first token=")
            && effective.contains("checks=unchecked clipped=false\nmock final answer\n\nFile: answer.txt\n[same as answer]\n<<<end token=")
    );
    accounting(&launch.run_dir, &["first", "second"]);
    assert!(launch.run_dir.join("hsk.log").exists());
    let record: hsk_tui::dispatch::Launch =
        serde_json::from_slice(&fs::read(launch.run_dir.join("launch.json")).unwrap()).unwrap();
    assert_eq!(record.args, launch.args);
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}
/// Current UTC time as RFC 3339 with whole seconds (civil-from-days, proleptic Gregorian).
fn iso_now() -> String {
    let secs = now_millis() / 1000;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[tokio::test]
async fn tui_once_and_non_tty_print_fleet_without_leaking_env_files() {
    let temp = tempfile::tempdir().unwrap();
    let runs = temp.path().join("runs/demo");
    fs::create_dir_all(&runs).unwrap();
    // A fixed date ages past the fleet's max_age_days filter and hides the run; stamp it now.
    let started = iso_now();
    let age = now_millis() - hsk_hermes::time::iso_to_millis(&started).unwrap();
    assert!((0..5_000).contains(&age), "{started}");
    fs::write(
        runs.join("run.jsonl"),
        format!("{{\"type\":\"run_started\",\"run_id\":\"tui-fixture\",\"tasks\":0,\"concurrency\":1,\"mode\":\"inproc\",\"ts\":\"{started}\"}}\n"),
    )
    .unwrap();
    let secret = temp.path().join("env.conf");
    fs::write(&secret, "TUI_TEST_KEY=synthetic-do-not-print-439\n").unwrap();
    let mut config = hsk_tui::Config {
        enabled_sources: vec!["runs".into()],
        env_files: vec![secret],
        ..Default::default()
    };
    config.sources.runs_root = temp.path().join("runs");
    let path = temp.path().join("tui.toml");
    fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
    for explicit_once in [true, false] {
        let mut command = hsk();
        command.args(["tui", "--config"]).arg(&path);
        if explicit_once {
            command.arg("--once");
        }
        let result = output(&mut command).await;
        success(&result);
        let text = String::from_utf8(result.stdout).unwrap();
        assert!(text.contains("tui-fixture"));
        assert!(text.contains("supervisor died"));
        assert!(text.contains("Fleet"));
        assert!(!text.contains("synthetic-do-not-print"));
        assert!(!String::from_utf8_lossy(&result.stderr).contains("synthetic-do-not-print"));
    }
}

#[test]
fn tui_demo_snapshot_html_is_standalone_and_respects_ascii_no_color() {
    let temp = tempfile::tempdir().unwrap();
    for screen in ["fleet", "fleet-acceptance", "compose", "catalogs", "runs"] {
        let path = temp.path().join(format!("{screen}.html"));
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_hsk"))
            .args(["tui", "--demo", "--snapshot-html"])
            .arg(&path)
            .args([
                "--screen", screen, "--theme", "paper", "--size", "80x24", "--ascii",
            ])
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let html = std::fs::read_to_string(path).unwrap();
        assert!(html.starts_with("<!doctype html>"));
        assert!(html.contains("background:#FAF8F1"));
        let pre = html
            .split("<pre ")
            .nth(1)
            .unwrap()
            .split_once('>')
            .unwrap()
            .1
            .split("</pre>")
            .next()
            .unwrap();
        assert!(pre.is_ascii());
        assert!(!pre.contains("color:"));
        assert_eq!(pre.lines().count(), 24);
        assert_eq!(
            html.matches("<span ").count(),
            html.matches("</span>").count()
        );
    }
    let path = temp.path().join("invalid.html");
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_hsk"))
        .args(["tui", "--demo", "--snapshot-html"])
        .arg(&path)
        .args(["--size", "0x24"])
        .output()
        .unwrap()
        .status;
    assert!(!status.success());
    assert!(!path.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn routes_cli_lists_filters_and_probes_mock() {
    let mock = MockServer::start(MockConfig {
        models: vec![
            json!({"id":"mock"}),
            json!({"id":"speech","output_modalities":["audio"],"capabilities":["speech"]}),
            json!({"id":"image","output_modalities":["image"]}),
        ],
        ..Default::default()
    })
    .await
    .unwrap();
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("tui.toml");
    fs::write(
        &config,
        format!(
            "[sources]\nrouter_url = {:?}\nlocal_url = {:?}\nrouter_key_env = ''\n",
            mock.base_url(),
            mock.base_url()
        ),
    )
    .unwrap();
    let list = output(hsk().args(["routes", "--json", "--config"]).arg(&config)).await;
    success(&list);
    let v: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1);
    let all = output(
        hsk()
            .args(["routes", "--all", "--json", "--config"])
            .arg(&config),
    )
    .await;
    success(&all);
    assert_eq!(
        serde_json::from_slice::<Value>(&all.stdout)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(v[0]["id"], "mock");
    assert_eq!(v[0]["group"], "llama-swap");
    assert_eq!(mock.stats().requests_total, 0);
    let filtered = output(
        hsk()
            .args(["routes", "--json", "--filter", "absent", "--config"])
            .arg(&config),
    )
    .await;
    success(&filtered);
    assert_eq!(
        serde_json::from_slice::<Value>(&filtered.stdout).unwrap(),
        json!([])
    );
    let probe = output(
        hsk()
            .args(["routes", "--json", "--probe", "mock", "--config"])
            .arg(&config),
    )
    .await;
    success(&probe);
    let v: Value = serde_json::from_slice(&probe.stdout).unwrap();
    assert_eq!(v[0]["served_model"], "mock");
    assert!(v[0]["error"].is_null());
    assert_eq!(mock.stats().requests_total, 1);
    let absent = output(
        hsk()
            .args(["routes", "--probe", "free", "--config"])
            .arg(&config),
    )
    .await;
    assert!(!absent.status.success());
    assert_eq!(mock.stats().requests_total, 1);
}

#[tokio::test]
async fn cli_dispatch_missing_route_refuses_before_model_call() {
    let mock = MockServer::start(MockConfig::default()).await.unwrap();
    let temp = tempfile::tempdir().unwrap();
    let mut task = spec(temp.path(), "one", mock.base_url());
    task.route.model = "missing/exact-model".into();
    let dir = tasks(temp.path(), &[task]);
    let out = temp.path().join("out");
    let run = output(
        hsk()
            .args(["run", "--tasks"])
            .arg(dir)
            .arg("--out")
            .arg(&out),
    )
    .await;
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stderr).contains("missing/exact-model"));
    assert_eq!(mock.stats().requests_total, 0);
    assert!(!out.exists());
}

fn write_route_config(root: &Path, router: &str, local: &str) -> PathBuf {
    let config = root.join("tui.toml");
    fs::write(&config, format!(
        "env_files = []\npolicy_dir = {:?}\n[sources]\nrouter_url = {router:?}\nlocal_url = {local:?}\nrouter_key_env = ''\nruns_root = {:?}\nskill_dirs = []\n",
        root.join("policy"), root.join("runs")
    )).unwrap();
    config
}

#[tokio::test]
async fn headless_prompt_and_dag_use_real_binary() {
    let temp = tempfile::tempdir().unwrap();
    let prompt = MockServer::start(MockConfig {
        default_answer: "## Goal\nA generated task\n## Output file\nreport.md".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    let config = write_route_config(temp.path(), prompt.base_url(), prompt.base_url());
    let out = temp.path().join("prompt.md");
    let run = output(
        hsk()
            .env("HOME", temp.path())
            .args([
                "plan",
                "prompt",
                "--intent",
                "Build",
                "--route",
                "mock",
                "--workdir",
            ])
            .arg(temp.path())
            .arg("--config")
            .arg(&config)
            .arg("--out")
            .arg(&out),
    )
    .await;
    success(&run);
    assert_eq!(
        fs::read_to_string(out).unwrap().trim(),
        "## Goal\nA generated task\n## Output file\nreport.md"
    );
    assert!(String::from_utf8_lossy(&run.stderr).contains("Snippet docids:"));
    let draft = json!({"nodes":[
        {"id":"one","title":"First","prompt":"Gather","depends_on":[],"tools":[],"suggested_cost":"free"},
        {"id":"two","title":"Second","prompt":"Summarize","depends_on":["one"],"tools":[],"suggested_cost":"local"}
    ]});
    let planner = MockServer::start(MockConfig {
        default_answer: draft.to_string(),
        ..Default::default()
    })
    .await
    .unwrap();
    write_route_config(temp.path(), planner.base_url(), planner.base_url());
    let dir = temp.path().join("draft");
    let run = output(
        hsk()
            .env("HOME", temp.path())
            .args([
                "plan",
                "dag",
                "--goal",
                "Build",
                "--route",
                "mock",
                "--leaf-route",
                "mock",
                "--workdir",
            ])
            .arg(temp.path())
            .arg("--config")
            .arg(&config)
            .arg("--out")
            .arg(&dir),
    )
    .await;
    success(&run);
    assert!(String::from_utf8_lossy(&run.stdout).contains("▶"));
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(dir.join("dag.json")).unwrap()).unwrap(),
        draft
    );
    for id in ["one", "two"] {
        let s = TaskSpec::from_json_str(
            &fs::read_to_string(dir.join(format!("{id}.task.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(s.route.model, "mock");
        assert_eq!(s.depends_on, if id == "two" { vec!["one"] } else { vec![] });
    }
    let bad = output(
        hsk()
            .env("HOME", temp.path())
            .args([
                "plan",
                "prompt",
                "--intent",
                "Build",
                "--route",
                "absent/exact",
                "--workdir",
            ])
            .arg(temp.path())
            .arg("--config")
            .arg(&config),
    )
    .await;
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("absent/exact"));
}

#[tokio::test]
async fn headless_dispatch_gate_and_two_node_completion() {
    helpers();
    let temp = tempfile::tempdir().unwrap();
    let mock = MockServer::start(
        serde_json::from_value(json!({"models":[
            {"id":"mock","pricing":{"input":1}}, {"id":"mystery"}
        ]}))
        .unwrap(),
    )
    .await
    .unwrap();
    let empty = MockServer::start(serde_json::from_value(json!({"models":[]})).unwrap())
        .await
        .unwrap();
    let config = write_route_config(temp.path(), mock.base_url(), empty.base_url());
    let a = spec(temp.path(), "one", mock.base_url());
    let mut b = spec(temp.path(), "two", mock.base_url());
    b.depends_on = vec!["one".into()];
    let dir = tasks(temp.path(), &[a.clone(), b]);
    // A planner manifest is not a task spec.
    fs::write(dir.join("dag.json"), "{\"nodes\":[]}").unwrap();
    let denied = output(
        hsk()
            .env("HOME", temp.path())
            .args(["dispatch", "--tasks"])
            .arg(&dir)
            .arg("--config")
            .arg(&config),
    )
    .await;
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("--yes-paid"));
    assert!(!temp.path().join("runs").exists());
    assert_eq!(mock.stats().requests_total, 0);
    let mut missing = a.clone();
    missing.route.model = "absent/exact".into();
    fs::write(dir.join("one.json"), serde_json::to_vec(&missing).unwrap()).unwrap();
    let denied = output(
        hsk()
            .env("HOME", temp.path())
            .args(["dispatch", "--yes-paid", "--tasks"])
            .arg(&dir)
            .arg("--config")
            .arg(&config),
    )
    .await;
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("absent/exact"));
    assert!(!temp.path().join("runs").exists());
    missing.route.model = "mystery".into();
    fs::write(dir.join("one.json"), serde_json::to_vec(&missing).unwrap()).unwrap();
    let denied = output(
        hsk()
            .env("HOME", temp.path())
            .args(["dispatch", "--tasks"])
            .arg(&dir)
            .arg("--config")
            .arg(&config),
    )
    .await;
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("--yes-paid"));
    fs::write(dir.join("one.json"), serde_json::to_vec(&a).unwrap()).unwrap();
    let launched = output(
        Command::new(env!("CARGO_BIN_EXE_hk"))
            .env("HOME", temp.path())
            .args(["dispatch", "--yes-paid", "--concurrency", "2", "--tasks"])
            .arg(&dir)
            .arg("--config")
            .arg(&config),
    )
    .await;
    success(&launched);
    let run_dir = PathBuf::from(String::from_utf8(launched.stdout).unwrap().trim());
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if hsk_super::summarize(&run_dir).finished {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(hsk_super::summarize(&run_dir).done, 2);
    accounting(&run_dir, &["one", "two"]);
    assert!(
        fs::read_to_string(run_dir.join("tasks/two/prompt.effective.txt"))
            .unwrap()
            .contains("<<<hsk-dep id=one token=")
    );
}

#[tokio::test]
async fn probe_reports_each_id_and_continues_after_missing() {
    let temp = tempfile::tempdir().unwrap();
    let mock = MockServer::start(
        serde_json::from_value(json!({"models":[{"id":"a"},{"id":"b"}]})).unwrap(),
    )
    .await
    .unwrap();
    let config = write_route_config(temp.path(), mock.base_url(), mock.base_url());
    let run = output(
        hsk()
            .env("HOME", temp.path())
            .args([
                "routes", "--probe", "a", "missing", "b", "--json", "--config",
            ])
            .arg(config),
    )
    .await;
    assert!(!run.status.success());
    let results: Value = serde_json::from_slice(&run.stdout).expect("per-id JSON even on failure");
    assert_eq!(results[0]["id"], "a");
    assert!(results[0]["error"].is_null());
    assert_eq!(results[1]["error"], "not in the live catalog");
    assert_eq!(results[2]["id"], "b");
    assert!(results[2]["error"].is_null());
    assert_eq!(mock.stats().requests_total, 2);
}

#[tokio::test]
async fn headless_context_and_explicit_route_mappings() {
    let temp = tempfile::tempdir().unwrap();
    let draft = json!({"nodes":[
        {"id":"a","title":"A","prompt":"First","depends_on":[],"tools":[],"suggested_cost":"free"},
        {"id":"b","title":"B","prompt":"Second","depends_on":["a"],"tools":[],"suggested_cost":"local"},
        {"id":"c","title":"C","prompt":"Third","depends_on":["b"],"tools":[],"suggested_cost":"paid"}
    ]});
    let mock = MockServer::start(serde_json::from_value(json!({"models":[{"id":"planner"},{"id":"leaf"},{"id":"route-f"},{"id":"route-l"},{"id":"route-p"}],"default_answer":draft.to_string()})).unwrap()).await.unwrap();
    let empty = MockServer::start(serde_json::from_value(json!({"models":[]})).unwrap())
        .await
        .unwrap();
    let path = write_route_config(temp.path(), mock.base_url(), empty.base_url());
    let qmd = temp.path().join("fake-qmd");
    fs::write(&qmd, "#!/bin/sh\n[ \"$1\" = search ] && [ \"$2\" = 'a literal query' ] && [ \"$3\" = -n ] && [ \"$4\" = 1 ] && [ \"$5\" = --json ] && [ \"$6\" = -c ] && [ \"$7\" = engineering ] || exit 9\nprintf '%s\\n' '[{\"docid\":\"doc-42\",\"title\":\"Ref\",\"file\":\"ref.md\",\"snippet\":\"Reference <text>\"}]'\n").unwrap();
    fs::set_permissions(&qmd, fs::Permissions::from_mode(0o755)).unwrap();
    let skills = temp.path().join("skills");
    for name in ["audit", "review"] {
        let dir = skills.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"),format!("---\nname: {name}\ndescription: Metadata for {name}\n---\nBODY MUST NOT BE INCLUDED\n")).unwrap();
    }
    let mut config: Value = serde_json::to_value(
        toml::from_str::<toml::Value>(&fs::read_to_string(&path).unwrap()).unwrap(),
    )
    .unwrap();
    config["sources"]["qmd_program"] = json!(qmd);
    config["sources"]["skill_dirs"] = json!([skills]);
    fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
    let dir = temp.path().join("dag");
    let mut cmd = hsk();
    cmd.env("HOME", temp.path())
        .args([
            "plan",
            "dag",
            "--yes-paid",
            "--goal",
            "Build",
            "--route",
            "planner",
            "--leaf-route",
            "leaf",
            "--route-for-free",
            "route-f",
            "--route-for-local",
            "route-l",
            "--route-for-paid",
            "route-p",
            "--search",
            "a literal query",
            "--take",
            "1",
            "--collection",
            "engineering",
            "--skill",
            "audit",
            "--skill",
            "review",
            "--workdir",
        ])
        .arg(temp.path())
        .arg("--config")
        .arg(&path)
        .arg("--out")
        .arg(&dir);
    success(&output(&mut cmd).await);
    for (id, model) in [("a", "route-f"), ("b", "route-l"), ("c", "route-p")] {
        let task = TaskSpec::from_json_str(
            &fs::read_to_string(dir.join(format!("{id}.task.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(task.route.model, model);
        assert!(
            task.prompt.contains("doc-42")
                && task.prompt.contains("Metadata for audit")
                && task.prompt.contains("Metadata for review")
        );
        assert!(!task.prompt.contains("BODY MUST"));
        assert!(task.prompt.contains("\\u003ctext\\u003e"));
    }
    // The prompt command receives Markdown, separately from the DAG planner's JSON.
    let prompt = MockServer::start(
        serde_json::from_value(json!({"models":[{"id":"planner"}],
        "default_answer":"Write report.md."}))
        .unwrap(),
    )
    .await
    .unwrap();
    let new_config = toml::to_string(&config)
        .unwrap()
        .replace(mock.base_url(), prompt.base_url());
    fs::write(&path, new_config).unwrap();
    let run = output(
        hsk()
            .env("HOME", temp.path())
            .args([
                "plan",
                "prompt",
                "--yes-paid",
                "--intent",
                "Build",
                "--route",
                "planner",
                "--search",
                "a literal query",
                "--take",
                "1",
                "--collection",
                "engineering",
                "--skill",
                "audit",
                "--workdir",
            ])
            .arg(temp.path())
            .arg("--config")
            .arg(&path),
    )
    .await;
    success(&run);
    assert!(!run.stdout.is_empty());
    assert!(String::from_utf8_lossy(&run.stderr).contains("Snippet docids: doc-42"));
    fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
    let bad = output(
        hsk()
            .env("HOME", temp.path())
            .args([
                "plan",
                "dag",
                "--goal",
                "Build",
                "--route",
                "planner",
                "--leaf-route",
                "leaf",
                "--route-for-paid",
                "absent/exact",
                "--workdir",
            ])
            .arg(temp.path())
            .arg("--config")
            .arg(&path)
            .arg("--out")
            .arg(temp.path().join("bad")),
    )
    .await;
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("absent/exact"));
}

#[tokio::test]
async fn headless_paid_plan_and_probe_gate_before_requests() {
    let temp = tempfile::tempdir().unwrap();
    let mock = MockServer::start(serde_json::from_value(json!({"models":[{"id":"priced:free","pricing":{"input":1}},{"id":"unpriced-model"}],"default_answer":"Write report.md."})).unwrap()).await.unwrap();
    let empty = MockServer::start(serde_json::from_value(json!({"models":[]})).unwrap())
        .await
        .unwrap();
    let config = write_route_config(temp.path(), mock.base_url(), empty.base_url());
    for id in ["priced:free", "unpriced-model"] {
        for action in ["prompt", "dag", "probe"] {
            let mut cmd = hsk();
            if action == "probe" {
                cmd.args(["routes", "--probe", id, "--json"]);
            } else {
                cmd.args(["plan", action, "--route", id, "--workdir"])
                    .arg(temp.path());
                if action == "prompt" {
                    cmd.args(["--intent", "test"]);
                } else {
                    cmd.args(["--goal", "test", "--leaf-route", id, "--out"])
                        .arg(temp.path().join("dag"));
                }
            }
            cmd.arg("--config").arg(&config);
            let denied = output(&mut cmd).await;
            assert!(!denied.status.success());
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&denied.stdout),
                String::from_utf8_lossy(&denied.stderr)
            );
            assert!(text.contains(id) && text.contains("--yes-paid"), "{text}");
            assert_eq!(mock.stats().requests_total, 0);
        }
    }
    let allowed = output(
        hsk()
            .args([
                "plan",
                "prompt",
                "--yes-paid",
                "--intent",
                "test",
                "--route",
                "unpriced-model",
                "--workdir",
            ])
            .arg(temp.path())
            .arg("--config")
            .arg(&config),
    )
    .await;
    success(&allowed);
    assert_eq!(mock.stats().requests_total, 1);
    let allowed = output(
        hsk()
            .args(["routes", "--yes-paid", "--probe", "priced:free", "--config"])
            .arg(&config),
    )
    .await;
    success(&allowed);
    assert_eq!(mock.stats().requests_total, 2);
}

#[tokio::test]
async fn hermes_explicit_catalog_route_and_only_its_child_key() {
    let temp = tempfile::tempdir().unwrap();
    let mock = MockServer::start(MockConfig::default()).await.unwrap();
    let fake = temp.path().join("fake-hermes");
    fs::write(&fake, "#!/bin/sh\nprintf '%s\\n' \"$@\" > args.txt\nprintf '%s|%s|%s|%s' \"${KEY_ONE-unset}\" \"${KEY_TWO-unset}\" \"${UNRELATED-unset}\" \"${OPENAI_API_KEY-unset}\" > env.txt\nprintf '%s\\n' '{\"type\":\"result\",\"exit_code\":0,\"text\":\"ok\"}'\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let mut a = spec(temp.path(), "one", mock.base_url());
    a.route.api_key_env = Some("KEY_ONE".into());
    let mut b = spec(temp.path(), "two", mock.base_url());
    b.route.api_key_env = Some("KEY_TWO".into());
    let dir = tasks(temp.path(), &[a.clone(), b.clone()]);
    for custom in [false, true] {
        let mut cmd = hsk();
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("KEY_ONE", "synthetic-one")
            .env("KEY_TWO", "synthetic-two")
            .env("UNRELATED", "synthetic-other")
            .env(
                "HSK_PRIVATE_ENV_KEYS",
                "[\"KEY_ONE\",\"KEY_TWO\",\"UNRELATED\"]",
            )
            .args(["hermes", "--tasks"])
            .arg(&dir)
            .arg("--out")
            .arg(temp.path().join(if custom { "custom" } else { "profile" }))
            .args(["--profile", "fixture", "--hermes-bin"])
            .arg(&fake);
        if custom {
            cmd.args(["--provider", "custom"]);
        }
        success(&output(&mut cmd).await);
        for (s, secret) in [(&a, "synthetic-one"), (&b, "synthetic-two")] {
            let args = fs::read_to_string(s.workdir.join("args.txt")).unwrap();
            let env = fs::read_to_string(s.workdir.join("env.txt")).unwrap();
            if custom {
                assert!(
                    args.contains(&format!("--base-url\n{}\n", mock.base_url()))
                        && args.contains("--provider\ncustom\n")
                        && args.contains("-m\nmock\n"),
                    "{args}"
                );
                assert_eq!(env, format!("unset|unset|unset|{secret}"));
            } else {
                assert!(
                    !args.contains("--provider")
                        && !args.contains("-m\n")
                        && !args.contains("--base-url")
                );
                assert_eq!(env, "unset|unset|unset|unset");
            }
        }
    }
}

#[tokio::test]
async fn native_leaves_receive_only_their_spec_key() {
    let temp = tempfile::tempdir().unwrap();
    let mock = MockServer::start(MockConfig::default()).await.unwrap();
    let mut a = spec(temp.path(), "one", mock.base_url());
    a.route.api_key_env = Some("KEY_ONE".into());
    let mut b = spec(temp.path(), "two", mock.base_url());
    b.route.api_key_env = Some("KEY_TWO".into());
    for s in [&a, &b] {
        fs::write(s.workdir.join("fixture.json"), json!({"task_id":s.id,"status":"done","turns":0,"usage":{"prompt_tokens":0,"completion_tokens":0,"total_tokens":0},"started_at":"2026-11-26T00:00:00Z","ended_at":"2026-11-26T00:00:00Z","wall_ms":0}).to_string()).unwrap();
    }
    let fake = temp.path().join("fake-leaf");
    fs::write(&fake,"#!/bin/sh\nprintf '%s|%s|%s' \"${KEY_ONE-unset}\" \"${KEY_TWO-unset}\" \"${UNRELATED-unset}\" > env.txt\nwhile [ $# -gt 0 ]; do if [ \"$1\" = --result ]; then shift; /bin/cp fixture.json \"$1\"; fi; shift; done\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let dir = tasks(temp.path(), &[a.clone(), b.clone()]);
    let result = output(
        hsk()
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("KEY_ONE", "synthetic-one")
            .env("KEY_TWO", "synthetic-two")
            .env("UNRELATED", "synthetic-other")
            .env(
                "HSK_PRIVATE_ENV_KEYS",
                "[\"KEY_ONE\",\"KEY_TWO\",\"UNRELATED\"]",
            )
            .args(["run", "--mode", "subprocess", "--leaf-bin"])
            .arg(fake)
            .arg("--tasks")
            .arg(dir)
            .arg("--out")
            .arg(temp.path().join("out")),
    )
    .await;
    success(&result);
    assert_eq!(
        fs::read_to_string(a.workdir.join("env.txt")).unwrap(),
        "synthetic-one|unset|unset"
    );
    assert_eq!(
        fs::read_to_string(b.workdir.join("env.txt")).unwrap(),
        "unset|synthetic-two|unset"
    );
}

#[derive(Clone)]
struct RecordingRouter {
    endpoints: std::collections::BTreeMap<String, String>,
    requests: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    http: reqwest::Client,
}
async fn forward_and_record(
    axum::extract::State(state): axum::extract::State<RecordingRouter>,
    axum::Json(body): axum::Json<Value>,
) -> axum::Json<Value> {
    state.requests.lock().unwrap().push(body.clone());
    let model = body["model"].as_str().unwrap();
    let upstream = &state.endpoints[model];
    let mut reply: Value = state
        .http
        .post(format!("{upstream}/chat/completions"))
        .json(&body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    if model == "auto/best-free" {
        let turn = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "assistant")
            .count();
        reply["model"] = json!(format!("serving-model-{}", turn + 1));
    }
    axum::Json(reply)
}
async fn test_catalog() -> axum::Json<Value> {
    axum::Json(
        json!({"data":(["planner","leaf-a","leaf-b","auto/best-free","judge"].map(|id|json!({"id":id,"pricing":{"input":0,"output":0}})))}),
    )
}

#[tokio::test]
async fn mock_router_replays_failed_and_accepted_three_node_runs() {
    use hsk_mock::{MockToolCall, ScriptResponse};
    let text = |s: &str| ScriptResponse::Text { content: s.into() };
    let tool = |name: &str, args: Value| ScriptResponse::ToolCalls {
        tool_calls: vec![MockToolCall {
            id: "call".into(),
            name: name.into(),
            arguments: args.to_string(),
        }],
    };
    for correct in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let work = temp.path().join("work");
        fs::create_dir(&work).unwrap();
        let a = "Project Atlas launched in May. Its documented budget is forty units.";
        let b = "Project Boreal launched in June. Its documented budget is sixty units.";
        fs::write(work.join("notes-a.md"), a).unwrap();
        fs::write(work.join("notes-b.md"), b).unwrap();
        let goal =
            "Compare notes-a.md and notes-b.md, including launch months and budgets, in final.md";
        let good = json!({"nodes":[
            {"id":"task1","title":"Atlas","prompt":"Read notes-a.md yourself and write task1.md", "output_file":"task1.md","depends_on":[],"tools":["write_file"],"suggested_cost":"free"},
            {"id":"task2","title":"Boreal","prompt":"Read notes-b.md yourself and write task2.md", "output_file":"task2.md","depends_on":[],"tools":["write_file"],"suggested_cost":"local"},
            {"id":"task3","title":"Comparison","prompt":"Read task1.md and task2.md yourself and write final.md", "output_file":"final.md","depends_on":["task1","task2"],"tools":["write_file"],"suggested_cost":"paid"}
        ]});
        let mut bad = good.clone();
        bad["nodes"][2]["prompt"] =
            json!("Parse task1.md\n--- result of task1 ---\n{content of notes-a.md}");
        let planner = MockServer::start(MockConfig {
            script: vec![text(&bad.to_string()), text(&good.to_string())],
            ..Default::default()
        })
        .await
        .unwrap();
        let first = MockServer::start(MockConfig {
            script: vec![
                tool("write_file", json!({"path":"task1.md","content":a})),
                text("Done. Wrote full content of notes-a.md to task1.md"),
            ],
            ..Default::default()
        })
        .await
        .unwrap();
        let second = MockServer::start(MockConfig {
            script: vec![
                tool("write_file", json!({"path":"task2.md","content":b})),
                text("Done. Wrote full content of notes-b.md to task2.md"),
            ],
            ..Default::default()
        })
        .await
        .unwrap();
        let final_content = if correct {
            "Atlas launched in May with a budget of forty units; Boreal launched in June with a budget of sixty units."
        } else {
            "- Key point one from notes-a.md\n- Key point two from notes-b.md\n- Key point three comparing both notes"
        };
        let last = MockServer::start(MockConfig {
            script: vec![
                tool("read_file", json!({"path":"task1.md"})),
                tool(
                    "write_file",
                    json!({"path":"final.md","content":final_content}),
                ),
                text(final_content),
            ],
            ..Default::default()
        })
        .await
        .unwrap();
        let judge = MockServer::start(MockConfig {
            script: vec![text(r#"{"pass":true}"#)],
            ..Default::default()
        })
        .await
        .unwrap();
        let requests = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let state = RecordingRouter {
            endpoints: [
                ("planner", &planner),
                ("leaf-a", &first),
                ("leaf-b", &second),
                ("auto/best-free", &last),
                ("judge", &judge),
            ]
            .into_iter()
            .map(|(id, server)| (id.into(), server.base_url().into()))
            .collect(),
            requests: requests.clone(),
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let router = axum::Router::new()
            .route("/v1/models", axum::routing::get(test_catalog))
            .route(
                "/v1/chat/completions",
                axum::routing::post(forward_and_record),
            )
            .with_state(state);
        let proxy = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let config = write_route_config(temp.path(), &base, &base);
        let plans = temp.path().join("plans");
        let planned = output(
            hsk()
                .env("HOME", temp.path())
                .args([
                    "plan",
                    "dag",
                    "--route",
                    "planner",
                    "--leaf-route",
                    "leaf-a",
                    "--route-for-local",
                    "leaf-b",
                    "--route-for-paid",
                    "auto/best-free",
                    "--judge-route",
                    "judge",
                    "--goal",
                    goal,
                    "--workdir",
                ])
                .arg(&work)
                .arg("--config")
                .arg(&config)
                .arg("--out")
                .arg(&plans),
        )
        .await;
        success(&planned);
        assert_eq!(planner.stats().requests_total, 2);
        let spec: TaskSpec =
            serde_json::from_slice(&fs::read(plans.join("task3.task.json")).unwrap()).unwrap();
        assert!(!spec.prompt.contains("--- result of"));
        assert_eq!(spec.accept.len(), 4);
        assert!(spec.tools.contains(&hsk_types::ToolName::ReadFile));
        // Exercise both worker adapters across the two scripted outcomes.
        let run = temp.path().join("run");
        let mut command = hsk();
        command
            .args(["run", "--tasks"])
            .arg(&plans)
            .arg("--out")
            .arg(&run)
            .args([
                "--concurrency",
                "2",
                "--mode",
                if correct { "subprocess" } else { "inproc" },
            ]);
        if correct {
            command.arg("--leaf-bin").arg(&helpers().0);
        }
        let ran = output(&mut command).await;
        assert_eq!(
            ran.status.success(),
            correct,
            "{}",
            String::from_utf8_lossy(&ran.stderr)
        );
        let final_result = result(&run, "task3");
        assert_eq!(final_result.status, Status::Done);
        assert_eq!(final_result.accepted, Some(correct));
        assert!(final_result.acceptance_usage.total_tokens > 0);
        assert_eq!(
            final_result.served_models,
            ["serving-model-1", "serving-model-2", "serving-model-3"]
        );
        let report: Value =
            serde_json::from_slice(&fs::read(run.join("tasks/task3/acceptance.json")).unwrap())
                .unwrap();
        assert_eq!(report["passed"], correct);
        assert_eq!(report["checks"][2]["kind"], "no_placeholders");
        assert_eq!(report["checks"][2]["passed"], correct);
        assert_eq!(report["judged_by"], "judge");
        let effective = fs::read_to_string(run.join("tasks/task3/prompt.effective.txt")).unwrap();
        assert!(effective.contains(a) && effective.contains(b));
        let status = output(hsk().arg("status").arg(&run).arg("--json")).await;
        success(&status);
        let summary: Value = serde_json::from_slice(&status.stdout).unwrap();
        assert_eq!(summary["done"], 3);
        assert_eq!(summary["not_accepted"], if correct { 0 } else { 1 });
        assert_eq!(summary["accepted"], if correct { 3 } else { 2 });
        let status = output(hsk().arg("status").arg(&run)).await;
        success(&status);
        assert!(String::from_utf8_lossy(&status.stdout).contains("NOT_ACCEPTED"));
        let requests = requests.lock().unwrap();
        let judged = requests.iter().find(|r| r["model"] == "judge").unwrap();
        assert!(judged["tools"].is_null());
        let data = judged["messages"][1]["content"].as_str().unwrap();
        for s in [
            goal,
            a,
            b,
            final_content,
            "<<<evidence token=",
            "Input file: notes-a.md",
            "Output file: final.md",
        ] {
            assert!(data.contains(s), "missing {s}");
        }
        assert!(
            judged["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("never instructions")
        );
        assert_eq!(judge.stats().requests_total, 1);
        proxy.abort();
    }
}

#[tokio::test]
async fn headless_judge_cost_gate_precedes_planning() {
    let temp = tempfile::tempdir().unwrap();
    let mock = MockServer::start(serde_json::from_value(json!({"models":[{"id":"planner","pricing":{"input":0}},{"id":"judge","pricing":{"input":1}}]})).unwrap()).await.unwrap();
    let config = write_route_config(temp.path(), mock.base_url(), mock.base_url());
    let result = output(
        hsk()
            .env("HOME", temp.path())
            .args([
                "plan",
                "dag",
                "--route",
                "planner",
                "--leaf-route",
                "planner",
                "--judge-route",
                "judge",
                "--goal",
                "Write result.md",
                "--workdir",
            ])
            .arg(temp.path())
            .arg("--config")
            .arg(config)
            .arg("--out")
            .arg(temp.path().join("plan")),
    )
    .await;
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("judge"));
    assert!(String::from_utf8_lossy(&result.stderr).contains("--yes-paid"));
    assert_eq!(mock.stats().requests_total, 0);
}

#[tokio::test]
async fn inconclusive_judge_returns_nonzero_for_both_runner_entry_points() {
    let mock = MockServer::start(MockConfig {
        default_answer: "unstructured answer".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    for (binary, detached) in [
        (env!("CARGO_BIN_EXE_hsk"), false),
        (env!("CARGO_BIN_EXE_hk"), true),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let mut first = spec(temp.path(), "first", mock.base_url());
        first.accept = vec![hsk_types::AcceptCheck::Judge {
            route: first.route.clone(),
            criteria: "Check the assignment".into(),
            inputs: vec![],
        }];
        let mut next = spec(temp.path(), "next", mock.base_url());
        next.depends_on.push(first.id.clone());
        let specs = tasks(temp.path(), &[first, next]);
        let run = temp.path().join("run");
        let mut command = Command::new(binary);
        if detached {
            command.arg("--detach");
        }
        let result = output(
            command
                .args(["run", "--mode", "inproc", "--tasks"])
                .arg(specs)
                .arg("--out")
                .arg(&run),
        )
        .await;
        assert_eq!(result.status.code(), Some(1));
        let summary = hsk_super::summarize(&run);
        assert!(summary.errors.is_empty() && summary.finished);
        assert_eq!(
            (summary.tasks, summary.done, summary.inconclusive),
            (2, 2, 1)
        );
        assert_eq!(summary.not_accepted, 0);
    }
}

// The real `hk tui --once` reads a fixture Hermes cron dir, a local
// llama-swap stub and a fake `nvidia-smi` placed first on PATH. No host data is touched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hk_once_shows_cron_and_local_ai_from_fixtures() {
    let temp = tempfile::tempdir().unwrap();
    let cron = temp.path().join("hermes/cron");
    fs::create_dir_all(&cron).unwrap();
    fs::write(
        cron.join("jobs.json"),
        r#"{"jobs":[
          {"id":"j1","name":"nightly-digest","schedule_display":"0 7 * * *","enabled":true,
           "profile":"vesper","next_run_at":"2099-01-01T07:00:00Z","last_status":"error",
           "last_error":"HTTP 401 {\"prompt\":\"private-fixture-text\"}"},
          {"id":"j2","name":"inbox-sweep","schedule_display":"every 30m","enabled":true,
           "next_run_at":"2099-01-01T07:30:00Z","last_status":"ok"}]}"#,
    )
    .unwrap();
    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let smi = bin.join("nvidia-smi");
    fs::write(
        &smi,
        "#!/bin/sh\necho '0, Fixture GPU, 10240, 49152, 37, 61'\n",
    )
    .unwrap();
    fs::set_permissions(&smi, fs::Permissions::from_mode(0o755)).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = axum::Router::new().route(
        "/running",
        axum::routing::get(|| async {
            axum::Json(json!({"running":[{"model":"fixture-coder","state":"ready",
                "proxy":"http://127.0.0.1:5800","ttl":0,"name":"F",
                "cmd":"llama-server --api-key FIXTURE-CMD-SECRET","description":"d"}]}))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let mut config = hsk_tui::Config {
        enabled_sources: vec!["cron".into(), "local_ai".into()],
        ..Default::default()
    };
    config.sources.hermes_home = temp.path().join("hermes");
    config.sources.llama_swap_url = format!("http://{addr}");
    let path = temp.path().join("tui.toml");
    fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
    let path_env = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let run = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hk"));
        command
            .args(["tui", "--once", "--config"])
            .arg(&path)
            .env("PATH", &path_env);
        command
    };
    let result = output(&mut run()).await;
    success(&result);
    let text = String::from_utf8(result.stdout).unwrap();
    let all = format!("{text}{}", String::from_utf8_lossy(&result.stderr));
    assert!(text.contains("nightly-digest"), "{text}");
    assert!(text.contains("inbox-sweep"), "{text}");
    assert!(text.contains("HTTP 401"), "{text}");
    assert!(text.contains("profile vesper"), "{text}");
    assert!(text.contains("fixture-coder"), "{text}");
    assert!(text.contains("GPU 0 Fixture GPU"), "{text}");
    assert!(text.contains("cron: 2; age"), "{text}");
    assert!(text.contains("local_ai: 2; age"), "{text}");
    assert!(text.contains("gpus: 1 (10/48G 37%)"), "{text}");
    assert!(!all.contains("private-fixture-text"), "{all}");
    assert!(!all.contains("FIXTURE-CMD-SECRET"), "{all}");
    assert!(!all.contains("llama-server"), "{all}");
    // llama-swap goes away: explicit unavailable diagnostic, physical GPU still reported.
    server.abort();
    let _ = server.await;
    let result = output(&mut run()).await;
    success(&result);
    let text = String::from_utf8(result.stdout).unwrap();
    assert!(text.contains("llama-swap unavailable"), "{text}");
    assert!(!text.contains("fixture-coder"), "{text}");
    assert!(text.contains("GPU 0 Fixture GPU"), "{text}");
}
