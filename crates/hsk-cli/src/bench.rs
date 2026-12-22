use crate::{Mode, executable, run_id, runner, sibling, succeeded};
use anyhow::{Context, Result, ensure};
use clap::Args;
use hsk_mock::{MockStats, MockToolCall, ScriptResponse};
use hsk_super::RunConfig;
use hsk_types::{Receipt, Status, TaskResult, TaskSpec};
use nix::sys::resource::{Resource, UsageWho, getrlimit, getrusage, setrlimit};
use serde::Serialize;
use serde_json::json;
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
};
use tokio_util::sync::CancellationToken;

#[derive(Args)]
pub(crate) struct BenchArgs {
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    tasks: u32,
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    concurrency: u32,
    #[arg(long, value_enum)]
    mode: Mode,
    #[arg(long, default_value_t = 200)]
    latency_ms: u64,
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u32).range(1..))]
    turns: u32,
    #[arg(long)]
    mock_bin: Option<PathBuf>,
    #[arg(long)]
    leaf_bin: Option<PathBuf>,
    #[arg(long)]
    out: PathBuf,
}

#[derive(Default)]
struct ProcStats {
    rss: u64,
    hwm: u64,
    threads: u64,
}

fn proc_stats(pid: u32) -> Result<ProcStats> {
    let text = fs::read_to_string(format!("/proc/{pid}/status"))?;
    let field = |name: &str| -> Result<u64> {
        text.lines()
            .find_map(|line| line.strip_prefix(name))
            .context(format!("missing {name} in process {pid}"))?
            .split_whitespace()
            .next()
            .context("empty proc field")?
            .parse()
            .map_err(Into::into)
    };
    Ok(ProcStats {
        rss: field("VmRSS:")?,
        hwm: field("VmHWM:")?,
        threads: field("Threads:")?,
    })
}

// Linux children are attached to the spawning thread, not necessarily the main thread.
fn children() -> Result<HashSet<u32>> {
    let mut children = HashSet::new();
    for task in fs::read_dir("/proc/self/task")? {
        let path = task?.path().join("children");
        if let Ok(text) = fs::read_to_string(path) {
            children.extend(
                text.split_whitespace()
                    .filter_map(|pid| pid.parse::<u32>().ok()),
            );
        }
    }
    Ok(children)
}

#[derive(Default, Serialize)]
struct Samples {
    kernel_sampled_peak_rss_kib: u64,
    kernel_threads_at_peak: u64,
    kernel_peak_threads: u64,
    children_peak_summed_rss_kib: u64,
    children_threads_at_peak: u64,
    sampled_child_pid: Option<u32>,
    sampled_child_threads: Option<u64>,
    peak_live_children: usize,
    mock_peak_rss_kib: u64,
    samples: u64,
    sample_errors: Vec<String>,
}

impl Samples {
    fn sample(&mut self, mock_pid: u32) -> Result<()> {
        let own = proc_stats(std::process::id())?;
        if own.rss >= self.kernel_sampled_peak_rss_kib {
            self.kernel_sampled_peak_rss_kib = own.rss;
            self.kernel_threads_at_peak = own.threads;
        }
        self.kernel_peak_threads = self.kernel_peak_threads.max(own.threads);
        if let Ok(mock) = proc_stats(mock_pid) {
            self.mock_peak_rss_kib = self.mock_peak_rss_kib.max(mock.hwm);
        }
        let mut rss = 0;
        let mut threads = 0;
        let mut count = 0;
        for pid in children()?.into_iter().filter(|pid| *pid != mock_pid) {
            // A child may exit between enumeration and reading status.
            if let Ok(child) = proc_stats(pid) {
                if self.sampled_child_pid.is_none() {
                    self.sampled_child_pid = Some(pid);
                    self.sampled_child_threads = Some(child.threads);
                }
                rss += child.rss;
                threads += child.threads;
                count += 1;
            }
        }
        if rss >= self.children_peak_summed_rss_kib {
            self.children_peak_summed_rss_kib = rss;
            self.children_threads_at_peak = threads;
        }
        self.peak_live_children = self.peak_live_children.max(count);
        self.samples += 1;
        Ok(())
    }
}

struct Sampler {
    stop: mpsc::Sender<()>,
    thread: Option<thread::JoinHandle<Samples>>,
}
impl Sampler {
    fn start(mock_pid: u32) -> Result<Self> {
        let (stop, rx) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("hsk-rss".into())
            .spawn(move || {
                let mut samples = Samples::default();
                loop {
                    if let Err(error) = samples.sample(mock_pid) {
                        samples.sample_errors.push(error.to_string());
                    }
                    if rx.recv_timeout(Duration::from_millis(100))
                        != Err(mpsc::RecvTimeoutError::Timeout)
                    {
                        break;
                    }
                }
                samples
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
    fn finish(mut self) -> Result<Samples> {
        let _ = self.stop.send(());
        self.thread
            .take()
            .context("sampler already stopped")?
            .join()
            .map_err(|_| anyhow::anyhow!("RSS sampler panicked"))
    }
}
impl Drop for Sampler {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn script(turns: u32) -> Vec<ScriptResponse> {
    let mut script = Vec::new();
    for turn in 0..turns - 1 {
        let (name, args) = if turn % 2 == 0 {
            (
                "write_file",
                json!({"path":"bench.txt", "content":"synthetic benchmark payload"}),
            )
        } else {
            ("read_file", json!({"path":"bench.txt"}))
        };
        script.push(ScriptResponse::ToolCalls {
            tool_calls: vec![MockToolCall {
                id: format!("call-{turn}"),
                name: name.into(),
                arguments: args.to_string(),
            }],
        });
    }
    script.push(ScriptResponse::Text {
        content: "benchmark complete".into(),
    });
    script
}

pub(crate) async fn run(
    args: BenchArgs,
    cancel: CancellationToken,
    environment: &hsk_sources::Environment,
) -> Result<u8> {
    // Raise before starting the mock; all children inherit the raised limit.
    let (soft, hard) = getrlimit(Resource::RLIMIT_NOFILE)?;
    setrlimit(Resource::RLIMIT_NOFILE, hard, hard)
        .context("raise open-file soft limit to hard limit")?;
    let (raised, _) = getrlimit(Resource::RLIMIT_NOFILE)?;
    let temp = tempfile::tempdir()?;
    let script_path = temp.path().join("script.json");
    fs::write(&script_path, serde_json::to_vec(&script(args.turns))?)?;
    let mock_log = temp.path().join("mock.stderr");
    let mut mock = Command::new(executable(
        &args
            .mock_bin
            .clone()
            .map(Ok)
            .unwrap_or_else(|| sibling("hsk-mock"))?,
    )?)
    .args([
        "--port",
        "0",
        "--latency-ms",
        &args.latency_ms.to_string(),
        "--script",
    ])
    .arg(&script_path)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(fs::File::create(&mock_log)?)
    .kill_on_drop(true)
    .spawn()
    .context("start hsk-mock")?;
    let mock_pid = mock.id().context("mock has no PID")?;
    let outcome = async {
        let stdout = mock.stdout.take().context("mock stdout missing")?;
        let mut reader = BufReader::new(stdout);
        let mut base_url = String::new();
        tokio::select! {
            _ = cancel.cancelled() => anyhow::bail!("benchmark cancelled during mock startup"),
            read = tokio::time::timeout(Duration::from_secs(15), reader.read_line(&mut base_url)) => { read.context("mock startup timed out")??; }
        }
        let base_url = base_url.trim();
        // Do not follow an arbitrary endpoint printed by a supplied executable.
        let url = reqwest::Url::parse(base_url).context("mock did not print a valid base URL")?;
        ensure!(url.scheme() == "http" && url.host_str() == Some("127.0.0.1") && url.port().is_some() && url.path() == "/v1", "mock must print http://127.0.0.1:<port>/v1");
        let specs_dir = temp.path().join("specs");
        fs::create_dir(&specs_dir)?;
        let budget = args.latency_ms.checked_mul(u64::from(args.turns)).context("latency/turns overflow")?.div_ceil(1000).saturating_mul(4).max(60);
        for index in 0..args.tasks {
            let id = format!("task-{index:05}");
            let workdir = temp.path().join(&id);
            fs::create_dir(&workdir)?;
            let spec: TaskSpec = serde_json::from_value(json!({
                "id":id, "prompt":"Write and read the benchmark file, then finish.", "workdir":workdir,
                "policy":{"name":"bench", "system_prompt":"Follow the scripted benchmark."},
                "route":{"base_url":base_url, "model":"mock"},
                "limits":{"max_turns":args.turns, "wall_clock_secs":budget},
                "tools":["write_file","read_file"], "result_file":"answer.txt"
            }))?;
            fs::write(specs_dir.join(format!("{id}.json")), serde_json::to_vec(&spec)?)?;
        }
        let specs = runner::load_tasks(&specs_dir)?;
        let worker = runner::leaf_worker(args.mode, args.leaf_bin.clone(), &specs, environment)?;
        let out = temp.path().join("run");
        let sampler = Sampler::start(mock_pid)?;
        let start = Instant::now();
        let summary = hsk_super::run_all(RunConfig { run_id: run_id(), out_dir: out.clone(), concurrency: args.concurrency as usize, max_attempts: 1, run_deadline_secs: None }, specs, worker, cancel.clone()).await;
        let wall_ms = start.elapsed().as_secs_f64() * 1000.0;
        let samples = sampler.finish()?;
        // Capture before reaping the mock: RUSAGE_CHILDREN then includes workers only.
        let child_peak = if matches!(args.mode, Mode::Subprocess) { Some(getrusage(UsageWho::RUSAGE_CHILDREN)?.max_rss()) } else { None };
        let mock_peak = proc_stats(mock_pid)?.hwm.max(samples.mock_peak_rss_kib);
        let http = reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).timeout(Duration::from_secs(10)).build()?;
        let stats: MockStats = http.get(format!("{}/stats", base_url.trim_end_matches("/v1"))).send().await?.error_for_status()?.json().await?;
        let mut failures = Vec::new();
        let mut latencies = Vec::new();
        let mut receipts = 0;
        for index in 0..args.tasks {
            let id = format!("task-{index:05}");
            let dir = out.join("tasks").join(&id);
            let checked = (|| -> Result<()> {
                let result: TaskResult = serde_json::from_slice(&fs::read(dir.join("result.json"))?)?;
                latencies.push(result.wall_ms);
                let receipt: Receipt = serde_json::from_slice(&fs::read(dir.join("receipt.json"))?)?;
                ensure!(receipt.task_id == id && receipt.status == result.status, "receipt disagrees with result");
                receipts += 1;
                ensure!(result.status == Status::Done, "task status {:?}: {:?}", result.status, result.error);
                ensure!(receipt.status == Status::Done && result.turns == args.turns, "unexpected receipt status or turn count");
                ensure!(fs::read_to_string(temp.path().join(&id).join("answer.txt"))? == "benchmark complete", "final answer missing or incorrect");
                if args.turns > 1 {
                    ensure!(fs::read_to_string(temp.path().join(&id).join("bench.txt"))? == "synthetic benchmark payload", "write_file did not produce the expected file");
                }
                let events = fs::read_to_string(dir.join("events.jsonl"))?;
                for line in events.lines() {
                    let event: hsk_types::WorkerEvent = serde_json::from_str(line)?;
                    if let hsk_types::WorkerEvent::ToolResult { ok, .. } = event { ensure!(ok, "scripted tool failed"); }
                }
                Ok(())
            })();
            if let Err(error) = checked {
                failures.push(json!({"task_id":id,"error":format!("{error:#}"), "worker_log":fs::read_to_string(dir.join("worker.log")).ok()}));
            }
        }
        latencies.sort_unstable();
        let percentile = |p: usize| -> u64 { if latencies.is_empty() { 0 } else { latencies[(latencies.len() * p).div_ceil(100) - 1] } };
        let expected_requests = u64::from(args.tasks) * u64::from(args.turns);
        let ok = succeeded(&summary) && failures.is_empty() && receipts == args.tasks && stats.requests_total == expected_requests && samples.sample_errors.is_empty();
        let kernel_peak = proc_stats(std::process::id())?.hwm;
        let result = json!({
            "schema":"hsk.bench.v1", "success":ok, "tasks":args.tasks, "concurrency":args.concurrency, "mode":args.mode,
            "latency_ms":args.latency_ms, "turns":args.turns, "wall_ms":wall_ms, "tasks_per_sec":f64::from(summary.done) * 1000.0 / wall_ms,
            "task_latency_ms":{"p50":percentile(50),"p95":percentile(95),"max":latencies.last().copied().unwrap_or(0)},
            "kernel_peak_rss_kib":kernel_peak, "largest_child_rss_kib":child_peak,
            "children_peak_summed_rss_kib":if matches!(args.mode, Mode::Subprocess) { Some(samples.children_peak_summed_rss_kib) } else { None },
            "mock_peak_rss_kib":mock_peak, "thread_count_at_peak":samples.kernel_threads_at_peak,
            "sampled_child_threads":samples.sampled_child_threads,
            "cpu_count":nix::unistd::sysconf(nix::unistd::SysconfVar::_NPROCESSORS_ONLN)?.context("CPU count unavailable")?,
            "available_parallelism":std::thread::available_parallelism()?.get(),
            "open_file_limit":{"soft_before":soft,"hard":hard,"soft_after":raised},
            "total_model_requests":stats.requests_total, "expected_model_requests":expected_requests, "mock_stats":stats,
            "receipts_verified":receipts, "sampling_interval_ms":100, "sampling":samples, "summary":summary, "failures":failures,
            "tokio_worker_threads_env":environment.get("TOKIO_WORKER_THREADS").ok(),
            "measurement_notes":"wall_ms covers run_all including ledger/results/receipts, excluding setup and verification; task latencies are final attempt wall times; RSS is KiB; kernel VmHWM is lifetime high water; thread_count_at_peak is at the highest sampled kernel RSS; live child RSS excludes mock, sums direct worker children, and is a non-atomic 100ms sample; RUSAGE_CHILDREN is read before mock reap"
        });
        write_json(&args.out, &result)?;
        println!("{}", serde_json::to_string(&result)?);
        Ok(if ok { 0 } else if cancel.is_cancelled() { 130 } else { 1 })
    }.await;
    // Always terminate and reap our separately measured mock, including error/cancel paths.
    let _ = mock.kill().await;
    let _ = mock.wait().await;
    outcome.with_context(|| {
        format!(
            "benchmark; mock stderr: {}",
            fs::read_to_string(&mock_log).unwrap_or_default()
        )
    })
}

fn write_json(path: &Path, value: &serde_json::Value) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(&mut temp, value)?;
    temp.persist(path)?;
    Ok(())
}
