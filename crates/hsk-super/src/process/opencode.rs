//! Native OpenCode sessions. The free catalog is a CLI surface, never an HTTP route.

use super::*;
use hsk_types::{AcceptCheck, ToolName, jail::Jail};
use serde_json::json;
use std::{collections::BTreeSet, io};
use tokio::io::AsyncReadExt;

const GRACE: Duration = Duration::from_secs(5);
const MAX_LINE: u64 = 8 * 1024 * 1024;

#[cfg(test)]
mod tests;

/// Native OpenCode adapter with a snapshot of the CLI's explicitly free model IDs.
pub struct OpenCodeWorker {
    program: PathBuf,
    private_env: Vec<String>,
    models: BTreeSet<String>,
}

fn free_id(id: &str) -> bool {
    id.strip_prefix("opencode/")
        .and_then(|s| s.strip_suffix("-free"))
        .is_some_and(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
        })
}

// Pipe I/O counts against the same deadline as inference. A child that ignores stdin,
// or a descendant that keeps stdout open after exit, cannot pin a supervisor slot.
async fn supervise<E: From<io::Error>>(
    child: &mut ProcessGuard,
    limit: Duration,
    cancel: &CancellationToken,
    exchange: impl Future<Output = Result<(), E>>,
) -> io::Result<(ProcessEnd, Result<(), E>)> {
    let stop = cancel.child_token();
    let wait = wait_child(child, limit, GRACE, &stop);
    tokio::pin!(wait, exchange);
    tokio::select! {
        result = &mut exchange => {
            if result.is_err() {
                stop.cancel();
            }
            Ok((wait.await?, result))
        }
        end = &mut wait => {
            let end = end?;
            let result = tokio::time::timeout(GRACE, exchange).await
                .unwrap_or_else(|_| Err(io::Error::other("OpenCode stream did not close").into()));
            Ok((end, result))
        }
    }
}

impl OpenCodeWorker {
    /// Ask the native executable for its catalog once, without sending a prompt.
    pub async fn discover(
        program: PathBuf,
        private_env: Vec<String>,
        cancel: &CancellationToken,
    ) -> io::Result<Self> {
        const CAP: u64 = 1024 * 1024;
        if cancel.is_cancelled() {
            return Err(io::Error::other("OpenCode discovery cancelled"));
        }
        let mut cmd = private_command(&program, &private_env, None);
        cmd.args(["models", "--standalone"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = ProcessGuard::new(cmd.spawn()?)?;
        let stdout = child
            .child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("missing catalog pipe"))?;
        let mut output = String::new();
        let (end, read) = supervise(&mut child, Duration::from_secs(30), cancel, async {
            stdout.take(CAP + 1).read_to_string(&mut output).await?;
            if output.len() as u64 > CAP {
                return Err(io::Error::other("oversized OpenCode catalog"));
            }
            Ok(())
        })
        .await?;
        read?;
        if end.interrupted.is_some() || !end.status.success() {
            return Err(io::Error::other(
                "OpenCode catalog unavailable, check 'opencode models --standalone'",
            ));
        }
        let models = output
            .lines()
            .filter(|id| free_id(id))
            .map(String::from)
            .collect();
        Ok(Self {
            program,
            private_env,
            models,
        })
    }

    /// Exact launchable native model names, in lexical order.
    pub fn models(&self) -> &BTreeSet<String> {
        &self.models
    }

    /// Check all destinations and capabilities before admitting a task to a native run.
    pub fn check(&self, spec: &TaskSpec) -> io::Result<()> {
        self.prepare(spec).map(|_| ())
    }

    fn prepare(&self, spec: &TaskSpec) -> io::Result<Jail> {
        if !self.models.contains(&spec.route.model) {
            return Err(io::Error::other(format!(
                "{} is unavailable as a native free model, see 'hk opencode models'",
                spec.route.model
            )));
        }
        if spec
            .accept
            .iter()
            .any(|c| matches!(c, AcceptCheck::Judge { .. }))
        {
            return Err(io::Error::other(
                "OpenCode runs require file checks or a separate review task in place of an HTTP judge",
            ));
        }
        if spec.tools.contains(&ToolName::WriteFile) {
            return Err(io::Error::other(
                "native edits are disabled, remove write_file and declare result_file for the final answer or patch",
            ));
        }
        let jail = Jail::new(&spec.workdir).map_err(io::Error::other)?;
        if let Some(path) = &spec.result_file {
            jail.write_target(path).map_err(io::Error::other)?;
        }
        Ok(jail)
    }
}

fn tool_name(tool: &ToolName) -> Option<&'static str> {
    match tool {
        ToolName::ReadFile => Some("read"),
        ToolName::ListDir => Some("glob"),
        ToolName::Search => Some("grep"),
        ToolName::WriteFile => None,
    }
}

// Use a child-local overlay. Leave provider credentials and on-disk configuration alone.
fn settings(spec: &TaskSpec, command: &Command) -> io::Result<String> {
    const KEY: &str = "OPENCODE_CONFIG_CONTENT";
    let stripped = command
        .as_std()
        .get_envs()
        .any(|(k, v)| k == KEY && v.is_none());
    let mut config: Value = match std::env::var(KEY) {
        _ if stripped => json!({}),
        Ok(s) if !s.trim().is_empty() => serde_json::from_str(&s)
            .map_err(|_| io::Error::other("expected a JSON object in OPENCODE_CONFIG_CONTENT"))?,
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(io::Error::other("invalid OpenCode config encoding"));
        }
        _ => json!({}),
    };
    if !config.is_object() || config.get("agent").is_some_and(|a| !a.is_object()) {
        return Err(io::Error::other(
            "expected OpenCode config and agent objects",
        ));
    }
    let mut permission = json!({"*":"deny"});
    for tool in spec.tools.iter().filter_map(tool_name) {
        permission[tool] = json!("allow");
    }
    config["agent"]["hk-swarm"] = json!({
        "mode":"primary", "steps":spec.limits.max_turns, "permission":permission,
    });
    config["share"] = json!("disabled");
    config["small_model"] = json!(spec.route.model);
    Ok(config.to_string())
}

#[async_trait]
impl Worker for OpenCodeWorker {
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
}

#[derive(Debug, thiserror::Error)]
enum Fault {
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("OpenCode returned an invalid or incomplete event stream")]
    Invalid,
    #[error("OpenCode reported an error")]
    Provider,
    #[error("OpenCode rate limited the request")]
    RateLimited,
    #[error("OpenCode reported a nonzero cost for a free model")]
    Cost,
    #[error("OpenCode token budget exceeded")]
    Budget,
    #[error("OpenCode reached the turn limit")]
    Turns,
    #[error("OpenCode stopped before completing an answer")]
    Truncated,
}

impl Fault {
    fn result(&self, spec: &TaskSpec) -> TaskResult {
        let (status, kind) = match self {
            Self::Budget => (Status::BudgetExceeded, "token_budget"),
            Self::Turns => (Status::MaxTurns, "max_turns"),
            Self::RateLimited => (Status::Failed, "rate_limit"),
            Self::Truncated => (Status::Failed, "truncated_output"),
            _ => (Status::Failed, "opencode"),
        };
        let mut result = outcome(spec, status, kind, self.to_string());
        if let Some(error) = &mut result.error {
            error.retryable = matches!(self, Self::RateLimited);
        }
        result
    }
}

#[derive(Default, PartialEq)]
enum Phase {
    #[default]
    Ready,
    Responding,
    Complete,
}

#[derive(Default)]
struct Transcript {
    phase: Phase,
    text: String,
    usage: Usage,
    turns: u32,
    tools: BTreeSet<String>,
    used_tool: bool,
}

impl Transcript {
    fn observe(&mut self, spec: &TaskSpec, record: &Value) -> Result<(), Fault> {
        let part = &record["part"];
        match record["type"].as_str() {
            Some("error") => {
                return Err(if record["error"]["data"]["statusCode"] == 429 {
                    Fault::RateLimited
                } else {
                    Fault::Provider
                });
            }
            Some("step_start") if self.phase == Phase::Ready => {
                self.phase = Phase::Responding;
                self.text.clear();
                self.used_tool = false;
                self.turns += 1;
            }
            Some("text") if self.phase == Phase::Responding => {
                let text = part["text"].as_str().ok_or(Fault::Invalid)?;
                if self.text.len() + text.len() > MAX_LINE as usize {
                    return Err(Fault::Invalid);
                }
                self.text.push_str(text);
            }
            Some("reasoning") if self.phase == Phase::Responding => {}
            Some("tool_use") if self.phase == Phase::Responding => {
                let tool = part["tool"].as_str().ok_or(Fault::Invalid)?;
                if !spec.tools.iter().any(|t| tool_name(t) == Some(tool)) {
                    return Err(Fault::Invalid);
                }
                self.tools.insert(tool.to_owned());
                self.used_tool = true;
            }
            Some("step_finish") if self.phase == Phase::Responding => {
                let tokens = &part["tokens"];
                let input = tokens["input"]
                    .as_u64()
                    .ok_or(Fault::Invalid)?
                    .saturating_add(tokens["cache"]["read"].as_u64().unwrap_or(0))
                    .saturating_add(tokens["cache"]["write"].as_u64().unwrap_or(0));
                let output = tokens["output"]
                    .as_u64()
                    .ok_or(Fault::Invalid)?
                    .saturating_add(tokens["reasoning"].as_u64().unwrap_or(0));
                let total = tokens["total"]
                    .as_u64()
                    .unwrap_or_else(|| input.saturating_add(output));
                self.usage.prompt_tokens = self.usage.prompt_tokens.saturating_add(input);
                self.usage.completion_tokens = self.usage.completion_tokens.saturating_add(output);
                self.usage.total_tokens = self.usage.total_tokens.saturating_add(total);
                if part["cost"].as_f64().ok_or(Fault::Invalid)? != 0.0 {
                    return Err(Fault::Cost);
                }
                let more = part["reason"] == "tool-calls";
                if spec.limits.token_budget.is_some_and(|n| {
                    self.usage.total_tokens > n || (more && self.usage.total_tokens == n)
                }) || spec
                    .policy
                    .max_output_tokens
                    .is_some_and(|n| output > u64::from(n))
                {
                    return Err(Fault::Budget);
                }
                if more != self.used_tool {
                    return Err(Fault::Invalid);
                }
                if more {
                    if self.turns >= spec.limits.max_turns {
                        return Err(Fault::Turns);
                    }
                    self.phase = Phase::Ready;
                } else if part["reason"] == "stop" && !self.text.trim().is_empty() {
                    self.phase = Phase::Complete;
                } else {
                    return Err(Fault::Truncated);
                }
            }
            _ => return Err(Fault::Invalid),
        }
        Ok(())
    }

    async fn read(
        &mut self,
        spec: &TaskSpec,
        stdout: tokio::process::ChildStdout,
    ) -> Result<(), Fault> {
        let mut input = BufReader::new(stdout);
        let mut line = Vec::new();
        loop {
            line.clear();
            let n = (&mut input)
                .take(MAX_LINE + 1)
                .read_until(b'\n', &mut line)
                .await?;
            if n == 0 {
                break;
            }
            if n as u64 > MAX_LINE {
                return Err(Fault::Invalid);
            }
            self.observe(
                spec,
                &serde_json::from_slice(&line).map_err(|_| Fault::Invalid)?,
            )?;
        }
        if self.phase != Phase::Complete {
            return Err(Fault::Invalid);
        }
        Ok(())
    }
}

impl OpenCodeWorker {
    async fn execute(
        &self,
        spec: &TaskSpec,
        events: &Path,
        cancel: &CancellationToken,
    ) -> io::Result<TaskResult> {
        if cancel.is_cancelled() {
            return Ok(outcome(
                spec,
                Status::Cancelled,
                "cancelled",
                "cancelled before launch".into(),
            ));
        }
        let jail = self.prepare(spec)?;
        let prompt = format!("{}\n\n{}", spec.policy.system_prompt, spec.prompt);
        if spec
            .limits
            .token_budget
            .is_some_and(|n| n < (prompt.len() as u64).div_ceil(3))
        {
            return Ok(Fault::Budget.result(spec));
        }
        let dir = task_dir(events)?;
        let mut file = OpenOptions::new().create(true).append(true).open(events)?;
        let mut cmd = command(&self.program, spec, false, &self.private_env);
        let config = settings(spec, &cmd)?;
        cmd.args([
            "run",
            "--standalone",
            "--format",
            "json",
            "--archived",
            "--agent",
            "hk-swarm",
            "--title",
            &spec.id,
            "--model",
            &spec.route.model,
        ])
        .env("OPENCODE_CONFIG_CONTENT", config)
        .stdout(Stdio::piped())
        .stderr(Stdio::from(log_file(&dir)?));
        let mut child = ProcessGuard::new(cmd.spawn()?)?;
        let mut worker = self.info();
        worker.pid = child.group.as_raw() as u32;
        save_worker(&dir, worker.clone(), &child)?;
        event(
            &mut file,
            WorkerEvent::Started {
                ts: now_rfc3339(),
                task_id: spec.id.clone(),
                worker,
            },
        )?;
        let mut stdin = child
            .child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("missing stdin"))?;
        let stdout = child
            .child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("missing stdout"))?;
        let mut stream = Transcript::default();
        let (end, read) = supervise(
            &mut child,
            Duration::from_secs(spec.limits.wall_clock_secs),
            cancel,
            async {
                stdin.write_all(prompt.as_bytes()).await?;
                drop(stdin);
                stream.read(spec, stdout).await
            },
        )
        .await?;
        let sidecar = serde_json::to_vec(&stream.tools).map_err(io::Error::other)?;
        atomic_bytes(&dir.join(crate::TOOL_USES_FILE), &sidecar).map_err(io::Error::other)?;
        let mut result = match read {
            Err(e) => e.result(spec),
            Ok(()) if !end.status.success() => {
                process_error(spec, format!("OpenCode exit {}", end.status))
            }
            Ok(()) => {
                let mut r = outcome(spec, Status::Done, "", String::new());
                r.error = None;
                r
            }
        };
        // Cancelling our own wait on a parse error is distinct from a supervisor cancellation.
        if (cancel.is_cancelled() || end.interrupted == Some(Status::TimedOut))
            && let Some(forced) = interrupted(spec, &end)
        {
            result = forced;
        }
        if stream.phase == Phase::Complete {
            result.final_text = Some(stream.text);
        }
        if result.status == Status::Done
            && let (Some(path), Some(text)) = (&spec.result_file, &result.final_text)
        {
            match jail.write(path, text) {
                Ok(path) => result.files_written.push(path),
                Err(e) => result = outcome(spec, Status::Failed, "result_file", e.to_string()),
            }
        }
        result.turns = stream.turns;
        result.usage = stream.usage;
        event(
            &mut file,
            WorkerEvent::Finished {
                ts: now_rfc3339(),
                task_id: spec.id.clone(),
                status: result.status.clone(),
            },
        )?;
        Ok(result)
    }
}
