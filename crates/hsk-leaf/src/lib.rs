//! A policy-driven, cancellable leaf worker with jailed file tools.
mod jail;
pub mod nudge;
mod tools;

use hsk_llm::{ChatClient, ChatRequest, Message, ToolCall};
use hsk_types::{
    ErrorInfo, Status, TaskResult, TaskSpec, ToolName, Usage, WorkerEvent, WorkerInfo, WorkerKind,
    now_rfc3339, sha256_hex,
};
use jail::Jail;
pub use nudge::{LeafNote, Nudge, NudgeConfig, NudgeKind, NudgeTrigger};
use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    path::Path,
    time::Duration,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Receives events synchronously, in execution order; implementations should not block or panic.
pub trait EventSink: Send {
    /// Record one event; the worker emits exactly one final Finished event.
    fn emit(&mut self, ev: &WorkerEvent);
    /// Record a leaf-only note such as a write-deadline nudge; the default ignores it.
    fn note(&mut self, _note: &LeafNote) {}
}

/// An append-only JSONL event file flushed after each event, retaining its first I/O error.
pub struct JsonlSink {
    file: File,
    error: Option<io::Error>,
}
impl JsonlSink {
    /// Open or create an append-only event file.
    pub fn new(path: impl AsRef<Path>) -> io::Result<Self> {
        Ok(Self {
            file: OpenOptions::new().create(true).append(true).open(path)?,
            error: None,
        })
    }
    /// Return the first write or flush error, if recording failed.
    pub fn error(&self) -> Option<&io::Error> {
        self.error.as_ref()
    }
}
impl JsonlSink {
    fn line(&mut self, value: &impl serde::Serialize) {
        if self.error.is_some() {
            return;
        }
        let result = (|| {
            serde_json::to_writer(&mut self.file, value)?;
            self.file.write_all(b"\n")?;
            self.file.flush()
        })();
        if let Err(error) = result {
            self.error = Some(error);
        }
    }
}
impl EventSink for JsonlSink {
    fn emit(&mut self, ev: &WorkerEvent) {
        self.line(ev);
    }
    fn note(&mut self, note: &LeafNote) {
        self.line(note);
    }
}

/// A task result plus leaf-only observations that `TaskResult` has no field for yet.
#[derive(Debug, Clone, PartialEq)]
pub struct LeafOutcome {
    /// The terminal task result.
    pub result: TaskResult,
    /// Write-deadline nudges sent during the task, in order.
    pub nudges: Vec<Nudge>,
}

/// `result.json` layout: every `TaskResult` field plus `nudges` when any were sent.
#[derive(serde::Serialize)]
pub struct ResultFile<'a> {
    /// The task result, flattened.
    #[serde(flatten)]
    pub result: &'a TaskResult,
    /// Nudges, omitted when empty so older readers see an unchanged file.
    #[serde(skip_serializing_if = "<[Nudge]>::is_empty")]
    pub nudges: &'a [Nudge],
}

enum State {
    Start,
    AwaitModel { turn: u32 },
    RunTools { turn: u32, calls: Vec<ToolCall> },
    Finish(Status),
}
fn error(kind: &str, message: impl ToString, retryable: bool) -> ErrorInfo {
    ErrorInfo {
        retry_after_ms: None,
        kind: kind.into(),
        message: message.to_string(),
        retryable,
    }
}
fn millis(duration: Duration) -> u64 {
    duration.as_millis().min(u64::MAX as u128) as u64
}

// Routes do not specify a tokenizer. Use the amended three-bytes-per-token estimate.
fn message_bytes(req: &ChatRequest) -> u64 {
    serde_json::to_vec(&req.messages).map_or(u64::MAX, |s| s.len() as u64)
}
fn input_reserve(req: &ChatRequest, reported_prompt: Option<(u64, u64)>) -> u64 {
    let bytes = message_bytes(req);
    match reported_prompt {
        Some((tokens, previous_bytes)) => {
            tokens.saturating_add(bytes.saturating_sub(previous_bytes).div_ceil(3))
        }
        None => bytes
            .saturating_add(serde_json::to_vec(&req.tools).map_or(u64::MAX, |s| s.len() as u64))
            .div_ceil(3),
    }
}
fn add_usage(total: &mut Usage, usage: &Usage) {
    total.prompt_tokens = total.prompt_tokens.saturating_add(usage.prompt_tokens);
    total.completion_tokens = total
        .completion_tokens
        .saturating_add(usage.completion_tokens);
    total.total_tokens = total.total_tokens.saturating_add(usage.total_tokens);
}

/// Run a task to one terminal result, converting validation, model, and output failures into statuses.
pub async fn run_task(
    spec: TaskSpec,
    client: &ChatClient,
    sink: &mut dyn EventSink,
    cancel: CancellationToken,
) -> TaskResult {
    run_task_outcome(spec, client, sink, cancel).await.result
}

/// Like [`run_task`], also returning the write-deadline nudges that were sent.
pub async fn run_task_outcome(
    spec: TaskSpec,
    client: &ChatClient,
    sink: &mut dyn EventSink,
    cancel: CancellationToken,
) -> LeafOutcome {
    let started = Instant::now();
    let expected = nudge::expected_outputs(&spec);
    let mut nudges: Vec<Nudge> = vec![];
    let mut nudge_config = NudgeConfig::default();
    let mut soft_sent = false;
    let mut forced_turn: Option<u32> = None;
    let mut last_assistant_text: Option<String> = None;
    let duration = Duration::from_secs(spec.limits.wall_clock_secs);
    let mut result = TaskResult {
        acceptance_note: None,
        accepted: None,
        acceptance_usage: Default::default(),
        task_id: spec.id.clone(),
        status: Status::Failed,
        final_text: None,
        turns: 0,
        usage: Usage {
            prompt_tokens: 0,
            completion_tokens: 0,
            total_tokens: 0,
        },
        started_at: now_rfc3339(),
        ended_at: String::new(),
        wall_ms: 0,
        error: None,
        served_models: vec![],
        files_written: vec![],
    };
    sink.emit(&WorkerEvent::Started {
        ts: result.started_at.clone(),
        task_id: spec.id.clone(),
        worker: WorkerInfo {
            kind: WorkerKind::Leaf,
            version: env!("CARGO_PKG_VERSION").into(),
            pid: std::process::id(),
            host: std::fs::read_to_string("/proc/sys/kernel/hostname")
                .map(|s| s.trim().to_owned())
                .unwrap_or_else(|_| "unknown".into()),
        },
    });
    let mut req = ChatRequest {
        model: spec.route.model.clone(),
        messages: vec![
            Message::System {
                content: spec.policy.system_prompt.clone(),
            },
            Message::User {
                content: spec.prompt.clone(),
            },
        ],
        tools: tools::definitions(&spec),
        temperature: spec.policy.temperature,
        max_tokens: spec.policy.max_output_tokens,
    };
    let mut reported_prompt = None;
    let mut jail = None;
    let mut state = State::Start;
    loop {
        state = match state {
            State::Start => {
                if let Err(e) = spec.validate() {
                    result.error = Some(error("invalid_spec", e, false));
                    State::Finish(Status::Failed)
                } else if let Err(e) =
                    NudgeConfig::from_metadata(&spec.metadata).map(|config| nudge_config = config)
                {
                    result.error = Some(error("invalid_spec", e, false));
                    State::Finish(Status::Failed)
                } else {
                    match Jail::new(&spec.workdir) {
                        Ok(value) => {
                            if let Some(path) = &spec.result_file
                                && let Err(e) = value.write_target(path)
                            {
                                result.error = Some(error("result_file", e, false));
                                state = State::Finish(Status::Failed);
                                continue;
                            }
                            jail = Some(value);
                            State::AwaitModel { turn: 1 }
                        }
                        Err(e) => {
                            result.error = Some(error("jail", e, false));
                            State::Finish(Status::Failed)
                        }
                    }
                }
            }
            State::AwaitModel { turn } => {
                if cancel.is_cancelled() {
                    State::Finish(Status::Cancelled)
                } else if started.elapsed() >= duration {
                    State::Finish(Status::TimedOut)
                } else if turn > spec.limits.max_turns {
                    State::Finish(Status::MaxTurns)
                } else {
                    if let Some(nudge) = write_deadline(
                        &spec,
                        &nudge_config,
                        &expected,
                        &result.files_written,
                        turn,
                        started.elapsed(),
                        duration,
                        &mut soft_sent,
                        &mut forced_turn,
                    ) {
                        let content = match nudge.kind {
                            NudgeKind::WriteDeadline => nudge::deadline_message(
                                &nudge.missing,
                                spec.limits.max_turns.saturating_sub(turn).saturating_add(1),
                            ),
                            NudgeKind::ForcedWrite => {
                                req.tools.retain(|tool| tool.name == "write_file");
                                nudge::final_message(&nudge.missing)
                            }
                        };
                        req.messages.push(Message::User { content });
                        sink.note(&LeafNote::LeafNudge(nudge.clone()));
                        nudges.push(nudge);
                    }
                    let reserve = input_reserve(&req, reported_prompt);
                    let remaining = spec.limits.token_budget.map(|budget| {
                        budget
                            .saturating_sub(result.usage.total_tokens)
                            .saturating_sub(reserve)
                    });
                    if remaining.is_some_and(|n| n < 16) {
                        State::Finish(Status::BudgetExceeded)
                    } else {
                        req.max_tokens = spec.policy.max_output_tokens.map(|limit| {
                            remaining.map_or(limit, |n| limit.min(n.min(u32::MAX as u64) as u32))
                        });
                        result.turns = turn;
                        sink.emit(&WorkerEvent::ModelRequest {
                            ts: now_rfc3339(),
                            task_id: spec.id.clone(),
                            turn,
                            messages: req.messages.len().min(u32::MAX as usize) as u32,
                        });
                        let call_start = Instant::now();
                        let remaining_wall = duration.saturating_sub(started.elapsed());
                        let response = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => { state = State::Finish(Status::Cancelled); continue; },
                            response = tokio::time::timeout(remaining_wall, client.chat_with_timeout(&req, remaining_wall)) => response,
                        };
                        match response {
                            Err(_) => State::Finish(Status::TimedOut),
                            Ok(Err(e)) => {
                                let mut info = error("model", &e, e.is_retryable());
                                match e {
                                    hsk_llm::LlmError::RateLimited { retry_after_ms } => {
                                        info.retry_after_ms = retry_after_ms;
                                    }
                                    hsk_llm::LlmError::GatewayRefused {
                                        code,
                                        retry_after_ms,
                                    } => {
                                        info.kind = "gateway_refused".into();
                                        info.message = code.into();
                                        info.retry_after_ms = retry_after_ms;
                                    }
                                    _ => {}
                                }
                                result.error = Some(info);
                                State::Finish(Status::Failed)
                            }
                            Ok(Ok(response)) => {
                                if let Some(model) = &response.model
                                    && !result.served_models.contains(model)
                                {
                                    result.served_models.push(model.clone());
                                }
                                if let Some(usage) = &response.usage {
                                    reported_prompt =
                                        Some((usage.prompt_tokens, message_bytes(&req)));
                                }
                                let accounting = hsk_types::ResponseAccounting {
                                    estimated: response.usage.is_none(),
                                    cached_tokens: response.cached_tokens,
                                    reasoning_tokens: response.reasoning_tokens,
                                    prompt_ms: response.prompt_ms,
                                    decode_ms: response.decode_ms,
                                };
                                let usage = response
                                    .usage
                                    .map(|u| Usage {
                                        prompt_tokens: u.prompt_tokens,
                                        completion_tokens: u.completion_tokens,
                                        total_tokens: u.total_tokens.max(
                                            u.prompt_tokens.saturating_add(u.completion_tokens),
                                        ),
                                    })
                                    .unwrap_or_else(|| {
                                        let completion = serde_json::to_vec(&response.message)
                                            .map_or(u64::MAX, |v| (v.len() as u64).div_ceil(3));
                                        Usage {
                                            prompt_tokens: reserve,
                                            completion_tokens: completion,
                                            total_tokens: reserve.saturating_add(completion),
                                        }
                                    });
                                add_usage(&mut result.usage, &usage);
                                sink.emit(&WorkerEvent::ModelResponse {
                                    served_model: response.model.clone(),
                                    accounting: Some(accounting),
                                    ts: now_rfc3339(),
                                    task_id: spec.id.clone(),
                                    turn,
                                    usage,
                                    finish_reason: response.finish_reason.clone(),
                                    latency_ms: millis(call_start.elapsed()),
                                });
                                if spec
                                    .limits
                                    .token_budget
                                    .is_some_and(|n| result.usage.total_tokens > n)
                                {
                                    State::Finish(Status::BudgetExceeded)
                                } else {
                                    req.messages.push(response.message.clone());
                                    match response.message {
                                        Message::Assistant {
                                            content,
                                            tool_calls,
                                        } if tool_calls.is_empty() => {
                                            let failure = match response.finish_reason.as_str() {
                                                "length" => Some(error(
                                                    "truncated_output",
                                                    "model output reached its length limit",
                                                    false,
                                                )),
                                                "content_filter" => Some(error(
                                                    "content_filter",
                                                    "model output was filtered",
                                                    false,
                                                )),
                                                _ if content
                                                    .as_deref()
                                                    .is_none_or(|text| text.trim().is_empty()) =>
                                                {
                                                    Some(error(
                                                        "empty_response",
                                                        "model returned no final text",
                                                        true,
                                                    ))
                                                }
                                                _ => None,
                                            };
                                            if let Some(error) = failure {
                                                result.error = Some(error);
                                                State::Finish(Status::Failed)
                                            } else {
                                                result.final_text = content;
                                                State::Finish(Status::Done)
                                            }
                                        }
                                        Message::Assistant {
                                            content,
                                            tool_calls,
                                        } => {
                                            last_assistant_text = content;
                                            State::RunTools {
                                                turn,
                                                calls: tool_calls,
                                            }
                                        }
                                        _ => {
                                            result.error = Some(error(
                                                "protocol",
                                                "model response must be an assistant message",
                                                false,
                                            ));
                                            State::Finish(Status::Failed)
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            State::RunTools { turn, calls } => {
                let Some(jail) = &jail else {
                    result.error = Some(error("jail", "jail not initialized", false));
                    state = State::Finish(Status::Failed);
                    continue;
                };
                let mut stopped = None;
                for call in calls {
                    if cancel.is_cancelled() {
                        stopped = Some(Status::Cancelled);
                        break;
                    }
                    if started.elapsed() >= duration {
                        stopped = Some(Status::TimedOut);
                        break;
                    }
                    let tool = tools::parse_name(&call.name);
                    let write_only = (forced_turn == Some(turn)
                        && tool.as_ref() != Some(&ToolName::WriteFile))
                    .then(|| "only write_file is available on the final write turn".to_owned());
                    if let Some(reason) = write_only
                        .or_else(|| tools::rejection(&spec, tool.as_ref(), &call.arguments))
                    {
                        sink.emit(&WorkerEvent::ToolRejected {
                            ts: now_rfc3339(),
                            task_id: spec.id.clone(),
                            turn,
                            name: call.name,
                            reason: reason.clone(),
                        });
                        req.messages.push(Message::Tool {
                            tool_call_id: call.id,
                            content: tools::rejected_output(
                                &reason,
                                spec.limits.max_tool_output_bytes,
                            ),
                        });
                        continue;
                    }
                    if let Some(tool) = &tool {
                        sink.emit(&WorkerEvent::ToolCall {
                            ts: now_rfc3339(),
                            task_id: spec.id.clone(),
                            turn,
                            tool: tool.clone(),
                            args_sha256: sha256_hex(call.arguments.as_bytes()),
                        });
                    }
                    let output = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => { stopped = Some(Status::Cancelled); None },
                        output = tokio::time::timeout(duration.saturating_sub(started.elapsed()), tools::execute(jail, &spec, tool.as_ref(), &call.arguments)) => match output {
                            Ok(output) => Some(output),
                            Err(_) => { stopped = Some(Status::TimedOut); None },
                        },
                    };
                    let Some(output) = output else {
                        if let Some(tool) = tool {
                            sink.emit(&WorkerEvent::ToolResult {
                                ts: now_rfc3339(),
                                task_id: spec.id.clone(),
                                turn,
                                tool,
                                ok: false,
                                bytes: 0,
                            });
                        }
                        break;
                    };
                    if let Some(path) = output.written
                        && !result.files_written.contains(&path)
                    {
                        result.files_written.push(path);
                    }
                    if let Some(tool) = tool {
                        sink.emit(&WorkerEvent::ToolResult {
                            ts: now_rfc3339(),
                            task_id: spec.id.clone(),
                            turn,
                            tool,
                            ok: output.ok,
                            bytes: output.content.len() as u64,
                        });
                    }
                    req.messages.push(Message::Tool {
                        tool_call_id: call.id,
                        content: output.content,
                    });
                }
                match stopped {
                    Some(status) => State::Finish(status),
                    // The forced final write produced every declared output: finish so the
                    // supervisor's acceptance checks judge the deliverable instead of MaxTurns.
                    None if forced_turn == Some(turn)
                        && nudge::missing_outputs(&expected, &result.files_written).is_empty() =>
                    {
                        result.final_text = Some(
                            last_assistant_text
                                .take()
                                .filter(|text| !text.trim().is_empty())
                                .unwrap_or_else(|| {
                                    format!(
                                        "Wrote {} on the final write turn.",
                                        expected
                                            .iter()
                                            .map(|p| p.display().to_string())
                                            .collect::<Vec<_>>()
                                            .join(", ")
                                    )
                                }),
                        );
                        State::Finish(Status::Done)
                    }
                    None if turn == u32::MAX => State::Finish(Status::MaxTurns),
                    None => State::AwaitModel { turn: turn + 1 },
                }
            }
            State::Finish(mut status) => {
                if status == Status::Done {
                    if cancel.is_cancelled() {
                        status = Status::Cancelled;
                    } else if started.elapsed() >= duration {
                        status = Status::TimedOut;
                    } else if let (Some(path), Some(text), Some(jail)) =
                        (&spec.result_file, &result.final_text, &jail)
                    {
                        match jail.write(path, text) {
                            Ok(path) => {
                                if !result.files_written.contains(&path) {
                                    result.files_written.push(path);
                                }
                            }
                            Err(e) => {
                                if let Some(path) = e.written_path()
                                    && !result.files_written.contains(&path)
                                {
                                    result.files_written.push(path);
                                }
                                result.error = Some(error("result_file", e, false));
                                status = Status::Failed;
                            }
                        }
                    }
                }
                result.status = status;
                result.ended_at = now_rfc3339();
                result.wall_ms = millis(started.elapsed());
                sink.emit(&WorkerEvent::Finished {
                    ts: result.ended_at.clone(),
                    task_id: spec.id.clone(),
                    status: result.status.clone(),
                });
                return LeafOutcome { result, nudges };
            }
        };
    }
}

/// Decide whether a nudge precedes model call `turn`, updating the once-only flags.
#[allow(clippy::too_many_arguments)]
fn write_deadline(
    spec: &TaskSpec,
    config: &NudgeConfig,
    expected: &[std::path::PathBuf],
    written: &[std::path::PathBuf],
    turn: u32,
    elapsed: Duration,
    wall: Duration,
    soft_sent: &mut bool,
    forced_turn: &mut Option<u32>,
) -> Option<Nudge> {
    if !config.enabled || expected.is_empty() || !spec.tools.contains(&ToolName::WriteFile) {
        return None;
    }
    let missing = nudge::missing_outputs(expected, written);
    if missing.is_empty() {
        return None;
    }
    let max = spec.limits.max_turns;
    let (kind, trigger) =
        if config.force_final_write && max >= 2 && turn == max && forced_turn.is_none() {
            *forced_turn = Some(turn);
            (NudgeKind::ForcedWrite, NudgeTrigger::FinalTurn)
        } else if *soft_sent {
            return None;
        } else {
            let trigger =
                config.soft_trigger(turn.saturating_sub(1), max, millis(elapsed), millis(wall))?;
            (NudgeKind::WriteDeadline, trigger)
        };
    *soft_sent = true;
    Some(Nudge {
        ts: now_rfc3339(),
        task_id: spec.id.clone(),
        turn,
        kind,
        trigger,
        missing,
    })
}
