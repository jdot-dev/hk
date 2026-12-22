use crate::run::atomic_bytes;
use crate::{Worker, async_trait, elapsed_ms, outcome};
use hsk_types::{
    AcceptCheck, ErrorInfo, Status, TaskResult, TaskSpec, Usage, WorkerEvent, WorkerInfo,
    WorkerKind, canonical_json, now_rfc3339,
};
use nix::sys::signal::{Signal, killpg};
use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid, waitpid};
use nix::unistd::Pid;
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

mod opencode;
pub use opencode::OpenCodeWorker;

/// Launch an external worker using literal argument-template substitution.
#[derive(Debug, Clone)]
pub struct SubprocessWorker {
    /// True only for the native leaf adapter, which needs its own spec credential.
    pub leaf: bool,
    /// Credential variable names to remove from unrelated workers.
    pub private_env: Vec<String>,
    /// Executable path or command resolved through PATH.
    pub program: PathBuf,
    /// Arguments supporting `{spec}`, `{events}`, `{result}`, `{task_id}`, and `{workdir}`.
    /// `{result}` names the durable task `result.json`, retained after worker exit.
    pub args_template: Vec<String>,
    /// Interval between group SIGTERM and SIGKILL; defaults to five seconds.
    pub grace_period: Duration,
}

impl SubprocessWorker {
    /// Construct an external worker with a five-second termination grace period.
    pub fn new(program: impl Into<PathBuf>, args_template: Vec<String>) -> Self {
        Self {
            program: program.into(),
            leaf: false,
            private_env: vec![],
            args_template,
            grace_period: Duration::from_secs(5),
        }
    }
}

/// Launch Hermes with per-invocation model selection and a private stream parser.
#[derive(Debug, Clone)]
pub struct HermesWorker {
    /// Catalog endpoint for an explicit custom-provider override.
    pub base_url: Option<String>,
    /// One credential variable to copy to the custom-provider child.
    pub api_key_env: Option<String>,
    /// Credential variable names to strip from this child.
    pub private_env: Vec<String>,
    /// Hermes executable, or a fake executable in tests.
    pub hermes_bin: PathBuf,
    /// Named Hermes profile.
    pub profile: String,
    /// Maximum turns passed to Hermes.
    pub max_turns: u32,
    /// Optional per-launch provider override.
    pub provider: Option<String>,
    /// Optional per-launch model override.
    pub model: Option<String>,
    /// Literal trailing arguments.
    pub extra_args: Vec<String>,
    /// Hermes budget headroom and SIGTERM-to-SIGKILL interval (default five seconds).
    pub grace_period: Duration,
}

impl HermesWorker {
    /// Construct a Hermes adapter without provider/model overrides and with five seconds of grace.
    pub fn new(hermes_bin: impl Into<PathBuf>, profile: impl Into<String>, max_turns: u32) -> Self {
        Self {
            hermes_bin: hermes_bin.into(),
            profile: profile.into(),
            max_turns,
            base_url: None,
            api_key_env: None,
            private_env: vec![],
            provider: None,
            model: None,
            extra_args: Vec::new(),
            grace_period: Duration::from_secs(5),
        }
    }
}

fn info(kind: WorkerKind) -> WorkerInfo {
    WorkerInfo {
        kind,
        version: env!("CARGO_PKG_VERSION").into(),
        pid: std::process::id(),
        host: fs::read_to_string("/proc/sys/kernel/hostname")
            .map(|s| s.trim().to_owned())
            .unwrap_or_else(|_| "unknown".into()),
    }
}

fn task_dir(events: &Path) -> std::io::Result<PathBuf> {
    let parent = events
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    fs::canonicalize(parent)
}

fn log_file(dir: &Path) -> std::io::Result<std::fs::File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("worker.log"))
}

fn private_command(program: &Path, private: &[String], keep: Option<&String>) -> Command {
    let mut command = Command::new(program);
    let names: Vec<String> = std::env::var("HSK_PRIVATE_ENV_KEYS")
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    for name in names.iter().chain(private) {
        if keep != Some(name) {
            command.env_remove(name);
        }
    }
    command
        .env_remove("HSK_PRIVATE_ENV_KEYS")
        .kill_on_drop(false)
        .process_group(0);
    command
}

fn command(program: &Path, spec: &TaskSpec, leaf: bool, private: &[String]) -> Command {
    let keep = spec.route.api_key_env.as_ref().filter(|_| leaf);
    let mut command = private_command(program, private, keep);
    for name in spec
        .route
        .api_key_env
        .iter()
        .chain(spec.accept.iter().filter_map(|c| match c {
            hsk_types::AcceptCheck::Judge { route, .. } => route.api_key_env.as_ref(),
            _ => None,
        }))
    {
        if keep != Some(name) {
            command.env_remove(name);
        }
    }
    command.current_dir(&spec.workdir).stdin(Stdio::piped());
    command
}

struct ProcessEnd {
    status: ExitStatus,
    interrupted: Option<Status>,
}

// The leader is never reaped before the final group signal, including on future drop.
struct ProcessGuard {
    child: Child,
    group: Pid,
    armed: bool,
}
impl ProcessGuard {
    fn new(child: Child) -> std::io::Result<Self> {
        let group = child
            .id()
            .and_then(|p| i32::try_from(p).ok())
            .filter(|p| *p > 0)
            .map(Pid::from_raw)
            .ok_or_else(|| std::io::Error::other("missing child PID"))?;
        Ok(Self {
            child,
            group,
            armed: true,
        })
    }
}
impl Drop for ProcessGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = killpg(self.group, Signal::SIGKILL);
            // SIGKILL has been sent; blocking wait reaps even if the runtime is shutting down.
            while matches!(waitpid(self.group, None), Err(nix::errno::Errno::EINTR)) {}
        }
    }
}
async fn exited(group: Pid) -> std::io::Result<()> {
    loop {
        match waitid(
            Id::Pid(group),
            WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT | WaitPidFlag::WNOHANG,
        ) {
            Ok(WaitStatus::StillAlive) | Err(nix::errno::Errno::EINTR) => {}
            Ok(_) => return Ok(()),
            Err(e) => return Err(e.into()),
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
async fn wait_child(
    process: &mut ProcessGuard,
    limit: Duration,
    grace: Duration,
    cancel: &CancellationToken,
) -> std::io::Result<ProcessEnd> {
    let interrupted = tokio::select! {
        biased;
        () = cancel.cancelled() => Some(Status::Cancelled),
        () = tokio::time::sleep(limit) => Some(Status::TimedOut),
        status = exited(process.group) => { status?; None }
    };
    if interrupted.is_some() {
        let _ = killpg(process.group, Signal::SIGTERM);
        // Exit is observed without reaping; end grace promptly but retain the PGID pin.
        if let Ok(result) = tokio::time::timeout(grace, exited(process.group)).await {
            result?;
        }
    }
    let _ = killpg(process.group, Signal::SIGKILL);
    let status = process.child.wait().await?;
    process.armed = false;
    Ok(ProcessEnd {
        status,
        interrupted,
    })
}

fn save_worker(dir: &Path, mut worker: WorkerInfo, process: &ProcessGuard) -> std::io::Result<()> {
    worker.pid = process.group.as_raw() as u32;
    atomic_bytes(
        &dir.join("worker-info.json"),
        canonical_json(&worker).as_bytes(),
    )
    .map_err(std::io::Error::other)
}

fn process_error(spec: &TaskSpec, error: impl std::fmt::Display) -> TaskResult {
    outcome(spec, Status::Failed, "process", error.to_string())
}

fn interrupted(spec: &TaskSpec, end: &ProcessEnd) -> Option<TaskResult> {
    end.interrupted.as_ref().map(|status| {
        outcome(
            spec,
            status.clone(),
            if *status == Status::TimedOut {
                "timeout"
            } else {
                "cancelled"
            },
            "worker process group terminated".into(),
        )
    })
}

fn timed(mut result: TaskResult, start: Instant, started_at: String) -> TaskResult {
    result.started_at = started_at;
    result.ended_at = now_rfc3339();
    result.wall_ms = elapsed_ms(start);
    result
}

// Substitute in one scan so placeholder-looking prompt paths are not expanded a second time.
fn expand(template: &str, replacements: &[(&str, String)]) -> String {
    let mut output = String::new();
    let mut rest = template;
    while !rest.is_empty() {
        if let Some((key, value)) = replacements.iter().find(|(key, _)| rest.starts_with(key)) {
            output.push_str(value);
            rest = &rest[key.len()..];
        } else if let Some(ch) = rest.chars().next() {
            output.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }
    output
}

#[async_trait]
impl Worker for SubprocessWorker {
    async fn run(&self, spec: TaskSpec, events: PathBuf, cancel: CancellationToken) -> TaskResult {
        let start = Instant::now();
        let started_at = now_rfc3339();
        let result = self
            .execute(&spec, &events, &cancel)
            .await
            .unwrap_or_else(|error| process_error(&spec, error));
        timed(result, start, started_at)
    }

    fn info(&self) -> WorkerInfo {
        info(WorkerKind::External)
    }

    fn confines_side_effects(&self) -> bool {
        self.leaf
    }
}

impl SubprocessWorker {
    async fn execute(
        &self,
        spec: &TaskSpec,
        events: &Path,
        cancel: &CancellationToken,
    ) -> std::io::Result<TaskResult> {
        if cancel.is_cancelled() {
            return Ok(outcome(
                spec,
                Status::Cancelled,
                "cancelled",
                "cancelled before launch".into(),
            ));
        }
        let dir = task_dir(events)?;
        // The worker writes the durable task result itself, including when this
        // supervisor is killed before it can reconcile the outcome and receipt.
        let result_path = dir.join("result.json");
        match fs::remove_file(&result_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let events = if events.is_absolute() {
            events.to_path_buf()
        } else {
            std::env::current_dir()?.join(events)
        };
        // Keep the submitted spec immutable for receipts; subprocesses need the effective prompt.
        // A retry may also run in a fresh jail, which changes the workdir.
        let persisted = fs::read(dir.join("spec.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<TaskSpec>(&bytes).ok());
        let relocated = persisted.is_some_and(|p| p.workdir != spec.workdir);
        // The child needs output paths for its file nudges. Grading material belongs
        // to the supervisor. This is data minimization, not a sandbox for local executables.
        let private_checks = spec
            .accept
            .iter()
            .any(|c| matches!(c, AcceptCheck::Exact { .. } | AcceptCheck::Judge { .. }));
        let effective_path = if private_checks
            || relocated
            || (spec.context_from_deps && !spec.depends_on.is_empty())
        {
            let path = dir.join("spec.effective.json");
            let mut child_spec = spec.clone();
            child_spec.accept.retain_mut(|check| match check {
                AcceptCheck::Judge { .. } => false,
                AcceptCheck::Exact { path, .. } => {
                    *check = AcceptCheck::FileExists { path: path.clone() };
                    true
                }
                _ => true,
            });
            let effective = serde_json::to_vec(&child_spec).map_err(std::io::Error::other)?;
            atomic_bytes(&path, &effective).map_err(std::io::Error::other)?;
            path
        } else {
            dir.join("spec.json")
        };
        let replacements = [
            ("{spec}", effective_path.to_string_lossy().into_owned()),
            ("{events}", events.to_string_lossy().into_owned()),
            ("{result}", result_path.to_string_lossy().into_owned()),
            ("{task_id}", spec.id.clone()),
            ("{workdir}", spec.workdir.to_string_lossy().into_owned()),
        ];
        let log = log_file(&dir)?;
        let mut cmd = command(&self.program, spec, self.leaf, &self.private_env);
        cmd.args(
            self.args_template
                .iter()
                .map(|arg| expand(arg, &replacements)),
        )
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log));
        let mut child = ProcessGuard::new(cmd.spawn()?)?;
        save_worker(&dir, self.info(), &child)?;
        let end = wait_child(
            &mut child,
            Duration::from_secs(spec.limits.wall_clock_secs).saturating_add(self.grace_period),
            self.grace_period,
            cancel,
        )
        .await?;
        let mut result = match fs::read(&result_path).and_then(|bytes| {
            serde_json::from_slice::<TaskResult>(&bytes).map_err(std::io::Error::other)
        }) {
            Ok(result) if result.task_id == spec.id => result,
            Ok(_) => process_error(spec, "worker result has the wrong task_id"),
            Err(error) => process_error(
                spec,
                format!(
                    "missing or unreadable worker result; process exit {:?}: {error}",
                    end.status.code()
                ),
            ),
        };
        if let Some(forced) = interrupted(spec, &end) {
            result.status = forced.status;
            result.error = forced.error;
            return Ok(result);
        }
        if !end.status.success() && end.status.code() != Some(result.status.exit_code()) {
            result.status = Status::Failed;
            result.error = Some(ErrorInfo {
                retry_after_ms: None,
                kind: "exit".into(),
                message: format!("process exit {:?} disagrees with result", end.status.code()),
                retryable: end.status.code() == Some(75),
            });
        }
        if end.status.code() == Some(75) {
            result.status = Status::Failed;
            if let Some(error) = &mut result.error {
                error.retryable = true;
            }
        }
        Ok(result)
    }
}

#[async_trait]
impl Worker for HermesWorker {
    async fn run(&self, spec: TaskSpec, events: PathBuf, cancel: CancellationToken) -> TaskResult {
        let start = Instant::now();
        let started_at = now_rfc3339();
        let result = self
            .execute(&spec, &events, &cancel)
            .await
            .unwrap_or_else(|error| process_error(&spec, error));
        timed(result, start, started_at)
    }

    fn info(&self) -> WorkerInfo {
        info(WorkerKind::Hermes)
    }
}

fn event(file: &mut std::fs::File, value: WorkerEvent) -> std::io::Result<()> {
    writeln!(file, "{}", canonical_json(&value))?;
    file.flush()
}

impl HermesWorker {
    async fn execute(
        &self,
        spec: &TaskSpec,
        events: &Path,
        cancel: &CancellationToken,
    ) -> std::io::Result<TaskResult> {
        if cancel.is_cancelled() {
            return Ok(outcome(
                spec,
                Status::Cancelled,
                "cancelled",
                "cancelled before launch".into(),
            ));
        }
        let dir = task_dir(events)?;
        let query = dir.join("query.txt");
        atomic_bytes(&query, spec.prompt.as_bytes()).map_err(std::io::Error::other)?;
        let log = log_file(&dir)?;
        let stdout_log = tokio::fs::File::from_std(log.try_clone()?);
        let mut events_file = OpenOptions::new().create(true).append(true).open(events)?;
        let mut cmd = command(&self.hermes_bin, spec, false, &self.private_env);
        cmd.arg("-p")
            .arg(&self.profile)
            .args([
                "chat",
                "--format",
                "stream-json",
                "--source",
                "tool",
                "--max-turns",
            ])
            .arg(self.max_turns.to_string())
            .arg("--run-budget")
            .arg(spec.limits.wall_clock_secs.to_string());
        if let Some(url) = &self.base_url {
            cmd.arg("--base-url").arg(url);
            if let Some(name) = &self.api_key_env {
                let key = std::env::var(name)
                    .map_err(|_| std::io::Error::other("Hermes catalog credential unavailable"))?;
                cmd.env("OPENAI_API_KEY", key);
            } else {
                cmd.env_remove("OPENAI_API_KEY");
            }
        }
        if let Some(provider) = &self.provider {
            cmd.arg("--provider").arg(provider);
        }
        if let Some(model) = &self.model {
            cmd.arg("-m").arg(model);
        }
        cmd.arg("--query-file")
            .arg(&query)
            .args(&self.extra_args)
            .stdout(Stdio::piped())
            .stderr(Stdio::from(log));
        let mut child = ProcessGuard::new(cmd.spawn()?)?;
        save_worker(&dir, self.info(), &child)?;
        let mut worker = self.info();
        worker.pid = child.group.as_raw() as u32;
        // Once spawned, even event or parser failures must pass through wait_child and reap.
        let event_error = event(
            &mut events_file,
            WorkerEvent::Started {
                ts: now_rfc3339(),
                task_id: spec.id.clone(),
                worker,
            },
        )
        .err();
        let stdout = child.child.stdout.take();
        let last = Arc::new(Mutex::new(None));
        let parsed = last.clone();
        let served = Arc::new(Mutex::new(Vec::new()));
        let observed = served.clone();
        let tools = Arc::new(Mutex::new(Vec::new()));
        let used = tools.clone();
        let mut reader = ReaderGuard(tokio::spawn(async move {
            let stdout = stdout.ok_or_else(|| std::io::Error::other("missing stdout pipe"))?;
            parse_stdout(stdout, stdout_log, parsed, observed, used).await
        }));
        let end = wait_child(
            &mut child,
            Duration::from_secs(spec.limits.wall_clock_secs).saturating_add(self.grace_period),
            self.grace_period,
            cancel,
        )
        .await?;
        if let Ok(joined) = tokio::time::timeout(self.grace_period, &mut reader.0).await {
            joined.map_err(std::io::Error::other)??;
        }
        drop(reader);
        let parsed = last.lock().unwrap_or_else(|e| e.into_inner()).take();
        let mut result = from_hermes(spec, parsed, &end.status);
        result.served_models = served.lock().unwrap_or_else(|e| e.into_inner()).clone();
        // Hermes tools can act outside the jail; the supervisor reads this before any retry.
        let tool_uses = tools.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let sidecar = serde_json::to_vec(&tool_uses).map_err(std::io::Error::other)?;
        atomic_bytes(&dir.join(crate::TOOL_USES_FILE), &sidecar).map_err(std::io::Error::other)?;
        if let Some(forced) = interrupted(spec, &end) {
            result.status = forced.status;
            result.error = forced.error;
        }
        if let Some(error) = event_error {
            return Err(error);
        }
        event(
            &mut events_file,
            WorkerEvent::Finished {
                ts: now_rfc3339(),
                task_id: spec.id.clone(),
                status: result.status.clone(),
            },
        )?;
        Ok(result)
    }
}

struct ReaderGuard(tokio::task::JoinHandle<std::io::Result<()>>);
impl Drop for ReaderGuard {
    fn drop(&mut self) {
        self.0.abort();
    }
}
async fn parse_stdout(
    stdout: tokio::process::ChildStdout,
    mut log: tokio::fs::File,
    last: Arc<Mutex<Option<Value>>>,
    served: Arc<Mutex<Vec<String>>>,
    tools: Arc<Mutex<Vec<String>>>,
) -> std::io::Result<()> {
    const CAP: usize = 8 * 1024 * 1024;
    let mut reader = BufReader::new(stdout);
    let mut line = Vec::new();
    let mut oversized = false;
    loop {
        let bytes = reader.fill_buf().await?;
        let eof = bytes.is_empty();
        let n = bytes
            .iter()
            .position(|b| *b == b'\n')
            .map_or(bytes.len(), |n| n + 1);
        let end = eof || bytes[n - 1] == b'\n';
        if !oversized {
            if line.len() + n > CAP {
                oversized = true;
                line.clear();
            } else {
                line.extend_from_slice(&bytes[..n]);
            }
        }
        if end {
            if !oversized
                && let Ok(value) = serde_json::from_slice::<Value>(&line)
                && value.is_object()
            {
                if value["type"] == "system"
                    && value["subtype"] == "init"
                    && let Some(model) = value["model"].as_str()
                {
                    let mut models = served.lock().unwrap_or_else(|e| e.into_inner());
                    if !models.iter().any(|m| m == model) {
                        models.push(model.into());
                    }
                }
                if value["type"] == "tool_use" {
                    let name = value["name"].as_str().unwrap_or("unknown");
                    tools
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(name.into());
                }
                if value["type"] == "result" {
                    *last.lock().unwrap_or_else(|e| e.into_inner()) = Some(value);
                }
            }
            line.clear();
            oversized = false;
        }
        log.write_all(&bytes[..n]).await?;
        reader.consume(n);
        if eof {
            break;
        }
    }
    log.flush().await
}

fn from_hermes(spec: &TaskSpec, value: Option<Value>, exit: &ExitStatus) -> TaskResult {
    let Some(value) = value else {
        let mut result = process_error(
            spec,
            format!("no result record; process exit {:?}", exit.code()),
        );
        if let Some(error) = &mut result.error {
            error.retryable = exit.code() == Some(75);
        }
        return result;
    };
    let error = value.get("error").filter(|value| !value.is_null());
    let code = value.get("exit_code").and_then(Value::as_i64);
    let failed = code != Some(0) || error.is_some() || exit.code() == Some(75);
    let mut result = outcome(
        spec,
        if failed { Status::Failed } else { Status::Done },
        "hermes",
        error
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| v.to_string())
            })
            .unwrap_or_else(|| format!("result exit {code:?}; process exit {:?}", exit.code())),
    );
    if !failed {
        result.error = None;
    }
    if let Some(error) = &mut result.error {
        error.retryable = exit.code() == Some(75);
    }
    result.final_text = value.get("text").and_then(Value::as_str).map(str::to_owned);
    let tokens = &value["tokens"];
    result.usage = Usage {
        prompt_tokens: tokens["input"].as_u64().unwrap_or(0),
        completion_tokens: tokens["output"].as_u64().unwrap_or(0),
        total_tokens: tokens["total"].as_u64().unwrap_or(0),
    };
    result.turns = value
        .get("turns")
        .and_then(Value::as_u64)
        .and_then(|n| n.try_into().ok())
        .unwrap_or(0);
    result.files_written = value
        .get("files_written")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    result
}
