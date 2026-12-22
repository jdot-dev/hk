use hsk_mock::{MockConfig, MockServer};
use hsk_types::{Status, TaskResult, TaskSpec, WorkerEvent};
use serde_json::json;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::process::Command;

fn task(root: &Path, base_url: &str) -> TaskSpec {
    serde_json::from_value(json!({
        "id":"binary", "prompt":"say hello", "workdir":root,
        "policy":{"name":"test","system_prompt":"test policy"},
        "route":{"base_url":base_url,"model":"mock"},
        "limits":{"wall_clock_secs":10}, "result_file":"answer.txt"
    }))
    .unwrap()
}
fn command(root: &Path, spec: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hsk-leaf"));
    command
        .current_dir(root)
        .args(["run", "--spec"])
        .arg(spec)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

#[tokio::test]
async fn json_and_toml_specs_produce_result_and_exit_line() {
    let server = MockServer::start(MockConfig::default()).await.unwrap();
    for extension in ["json", "toml"] {
        let root = tempfile::tempdir().unwrap();
        let spec = task(root.path(), server.base_url());
        let path = root.path().join(format!("spec.{extension}"));
        let text = if extension == "json" {
            serde_json::to_string(&spec).unwrap()
        } else {
            toml::to_string(&spec).unwrap()
        };
        std::fs::write(&path, text).unwrap();
        let output = command(root.path(), &path).output().await.unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "mock final answer\n"
        );
        assert!(
            String::from_utf8(output.stderr)
                .unwrap()
                .ends_with("EXIT=0\n")
        );
        let result: TaskResult =
            serde_json::from_slice(&std::fs::read(root.path().join("result.json")).unwrap())
                .unwrap();
        assert_eq!(result.status, Status::Done);
        assert_eq!(
            std::fs::read_to_string(root.path().join("answer.txt")).unwrap(),
            "mock final answer"
        );
        let events = std::fs::read_to_string(root.path().join("events.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<WorkerEvent>(line).unwrap())
            .collect::<Vec<_>>();
        assert!(matches!(
            events.last(),
            Some(WorkerEvent::Finished {
                status: Status::Done,
                ..
            })
        ));
    }
}

#[tokio::test]
async fn missing_api_key_fails_before_any_request() {
    let server = MockServer::start(MockConfig::default()).await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut spec = task(root.path(), server.base_url());
    spec.route.api_key_env = Some("HSK_LEAF_TEST_MISSING_API_KEY".into());
    let path = root.path().join("spec.json");
    std::fs::write(&path, serde_json::to_vec(&spec).unwrap()).unwrap();
    let output = command(root.path(), &path)
        .env_remove("HSK_LEAF_TEST_MISSING_API_KEY")
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("HSK_LEAF_TEST_MISSING_API_KEY"));
    assert!(stderr.contains("missing"));
    assert!(stderr.ends_with("EXIT=1\n"));
    assert_eq!(server.stats().requests_total, 0);
}

#[cfg(unix)]
#[tokio::test]
async fn sigterm_and_sigint_cancel_slow_calls_with_exit_130() {
    for signal in [
        nix::sys::signal::Signal::SIGTERM,
        nix::sys::signal::Signal::SIGINT,
    ] {
        let server = MockServer::start(MockConfig {
            latency_ms: 5000,
            ..Default::default()
        })
        .await
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("spec.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&task(root.path(), server.base_url())).unwrap(),
        )
        .unwrap();
        let child = command(root.path(), &path).spawn().unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while server.stats().requests_total == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(child.id().unwrap() as i32),
            signal,
        )
        .unwrap();
        let output = tokio::time::timeout(Duration::from_secs(2), child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(130),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8(output.stderr)
                .unwrap()
                .ends_with("EXIT=130\n")
        );
        let result: TaskResult =
            serde_json::from_slice(&std::fs::read(root.path().join("result.json")).unwrap())
                .unwrap();
        assert_eq!(result.status, Status::Cancelled);
        assert_eq!(result.turns, 1);
    }
}

#[tokio::test]
async fn explicit_outputs_and_failed_status_exit_code() {
    let server = MockServer::start(MockConfig {
        status_sequence: vec![400],
        ..Default::default()
    })
    .await
    .unwrap();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("spec.json");
    std::fs::write(
        &path,
        serde_json::to_vec(&task(root.path(), server.base_url())).unwrap(),
    )
    .unwrap();
    let output = command(root.path(), &path)
        .args([
            "--result",
            "custom-result.json",
            "--events",
            "custom-events.jsonl",
        ])
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .ends_with("EXIT=1\n")
    );
    let result: TaskResult =
        serde_json::from_slice(&std::fs::read(root.path().join("custom-result.json")).unwrap())
            .unwrap();
    assert_eq!(result.status, Status::Failed);
    assert!(!result.error.unwrap().retryable);
    assert!(root.path().join("custom-events.jsonl").is_file());
}

#[tokio::test]
async fn version_is_available_without_a_spec() {
    let output = Command::new(env!("CARGO_BIN_EXE_hsk-leaf"))
        .arg("--version")
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        concat!("hsk-leaf ", env!("CARGO_PKG_VERSION"), "\n")
    );
}

#[tokio::test]
async fn stdin_eof_cancels_only_when_enabled() {
    use tokio::io::AsyncWriteExt;
    let server = MockServer::start(MockConfig {
        latency_ms: 5000,
        ..Default::default()
    })
    .await
    .unwrap();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("spec.json");
    std::fs::write(
        &path,
        serde_json::to_vec(&task(root.path(), server.base_url())).unwrap(),
    )
    .unwrap();
    let mut child = command(root.path(), &path)
        .arg("--exit-on-stdin-eof")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"ignored input\n").await.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while server.stats().requests_total == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    #[cfg(target_os = "linux")]
    {
        let status =
            std::fs::read_to_string(format!("/proc/{}/status", child.id().unwrap())).unwrap();
        let threads: u32 = status
            .lines()
            .find_map(|line| line.strip_prefix("Threads:"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(
            threads, 2,
            "one runtime thread and one stdin watcher during a call"
        );
    }
    drop(stdin);
    let output = tokio::time::timeout(Duration::from_secs(3), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output.status.code(), Some(130));
    assert!(String::from_utf8_lossy(&output.stderr).ends_with("EXIT=130\n"));
    let result: TaskResult =
        serde_json::from_slice(&std::fs::read(root.path().join("result.json")).unwrap()).unwrap();
    assert_eq!(result.status, Status::Cancelled);
    let events = std::fs::read_to_string(root.path().join("events.jsonl")).unwrap();
    assert!(matches!(
        serde_json::from_str::<WorkerEvent>(events.lines().last().unwrap()).unwrap(),
        WorkerEvent::Finished {
            status: Status::Cancelled,
            ..
        }
    ));

    let server = MockServer::start(MockConfig::default()).await.unwrap();
    std::fs::write(
        &path,
        serde_json::to_vec(&task(root.path(), server.base_url())).unwrap(),
    )
    .unwrap();
    // EOF is ignored by default, and an open pipe cannot delay normal exit with the flag.
    for enabled in [false, true] {
        let mut command = command(root.path(), &path);
        command.stdin(if enabled {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        if enabled {
            command.arg("--exit-on-stdin-eof");
        }
        let mut child = command.spawn().unwrap();
        let _open_stdin = child.stdin.take();
        let output = tokio::time::timeout(Duration::from_secs(3), child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(output.status.code(), Some(0));
        let result: TaskResult =
            serde_json::from_slice(&std::fs::read(root.path().join("result.json")).unwrap())
                .unwrap();
        assert_eq!(result.status, Status::Done);
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn leaf_has_one_runtime_thread_and_kernel_hostname_without_environment() {
    let server = MockServer::start(MockConfig {
        latency_ms: 10_000,
        ..Default::default()
    })
    .await
    .unwrap();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("spec.json");
    std::fs::write(
        &path,
        serde_json::to_vec(&task(root.path(), server.base_url())).unwrap(),
    )
    .unwrap();
    let mut child = command(root.path(), &path)
        .env_remove("HOSTNAME")
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while server.stats().requests_total == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let status = std::fs::read_to_string(format!("/proc/{}/status", child.id().unwrap())).unwrap();
    let threads: u32 = status
        .lines()
        .find_map(|line| line.strip_prefix("Threads:"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let text = std::fs::read_to_string(root.path().join("events.jsonl")).unwrap();
    let event: WorkerEvent = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    child.kill().await.unwrap();
    child.wait().await.unwrap();
    assert_eq!(threads, 1);
    let WorkerEvent::Started { worker, .. } = event else {
        panic!()
    };
    assert_eq!(
        worker.host,
        std::fs::read_to_string("/proc/sys/kernel/hostname")
            .unwrap()
            .trim()
    );
}
