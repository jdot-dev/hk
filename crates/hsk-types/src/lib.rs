//! Shared task, event, result, and receipt contracts for the swarm kernel.

use std::collections::BTreeMap;
use std::path::{Component, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

mod acceptance;
mod review;
pub use review::{ReviewBrief, ReviewSource, ReviewVerdict};
/// Shared capability-backed file jail.
pub mod jail;
pub use acceptance::*;

/// A task and the policy, route, tools, and limits used to execute it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskSpec {
    /// Supervisor-run acceptance checks, in execution order.
    #[serde(default)]
    pub accept: Vec<AcceptCheck>,
    /// Unique identifier within a run, using 1–64 ASCII letters, digits, dots, underscores, or hyphens.
    pub id: String,
    /// Task text supplied to the worker.
    pub prompt: String,
    /// Task ids whose successful final results are required before this task starts.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Append dependency results to the worker prompt in dependency order.
    #[serde(default = "default_context_from_deps")]
    pub context_from_deps: bool,
    /// Existing absolute directory used as the file-tool jail root.
    pub workdir: PathBuf,
    /// Inline worker policy.
    pub policy: Policy,
    /// Model endpoint and model selection.
    pub route: ModelRoute,
    /// Execution limits.
    pub limits: Limits,
    /// Tools enabled for this task.
    #[serde(default)]
    pub tools: Vec<ToolName>,
    /// Optional relative destination for the final text within the workdir.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_file: Option<PathBuf>,
    /// Caller-supplied metadata.
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

fn default_context_from_deps() -> bool {
    true
}

/// Runtime policy supplied independently of the kernel implementation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Policy {
    /// Policy identifier.
    pub name: String,
    /// System instructions for the worker.
    pub system_prompt: String,
    /// Overrides for the kernel's default tool descriptions.
    #[serde(default)]
    pub tool_descriptions: BTreeMap<ToolName, String>,
    /// Optional sampling temperature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// Optional output token limit per model request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
}

/// An OpenAI-compatible endpoint and model, with an optional credential variable name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelRoute {
    /// Base URL of the model API.
    pub base_url: String,
    /// Model identifier sent to the API.
    pub model: String,
    /// Name of the environment variable containing the API key, never the key itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
}

/// Execution budgets for a single task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Limits {
    /// Maximum number of model calls.
    pub max_turns: u32,
    /// Optional total token budget across the task.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_budget: Option<u64>,
    /// Maximum elapsed time in seconds.
    pub wall_clock_secs: u64,
    /// Maximum bytes retained per tool result.
    pub max_tool_output_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_turns: 12,
            token_budget: None,
            wall_clock_secs: 300,
            max_tool_output_bytes: 65536,
        }
    }
}

/// A built-in file tool that can be enabled by a task.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolName {
    /// Read a file in the jail.
    ReadFile,
    /// Write a file in the jail.
    WriteFile,
    /// List a directory in the jail.
    ListDir,
    /// Search text files in the jail.
    Search,
}

/// Terminal task status.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Task completed successfully.
    Done,
    /// Task failed.
    Failed,
    /// Task was cancelled.
    Cancelled,
    /// Wall-clock limit expired.
    TimedOut,
    /// Total token budget was exhausted.
    BudgetExceeded,
    /// Maximum model-call count was reached.
    MaxTurns,
}

impl Status {
    /// Return the process exit code corresponding to this terminal status.
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Done => 0,
            Self::Failed => 1,
            Self::Cancelled => 130,
            Self::TimedOut => 124,
            Self::BudgetExceeded => 3,
            Self::MaxTurns => 4,
        }
    }
}

/// Aggregate model token usage.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    /// Input tokens consumed.
    pub prompt_tokens: u64,
    /// Output tokens generated.
    pub completion_tokens: u64,
    /// Total tokens consumed.
    pub total_tokens: u64,
}

/// A portable error description recorded in a task result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorInfo {
    /// Provider retry delay in milliseconds.
    #[serde(default)]
    pub retry_after_ms: Option<u64>,
    /// Machine-readable error category.
    pub kind: String,
    /// Human-readable failure details.
    pub message: String,
    /// Whether a supervisor may retry the task.
    pub retryable: bool,
}

/// Final outcome of a task attempt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskResult {
    /// Explanation when acceptance could not determine a verdict.
    #[serde(default)]
    pub acceptance_note: Option<String>,
    /// Supervisor acceptance verdict; absent when no checks ran.
    #[serde(default)]
    pub accepted: Option<bool>,
    /// Tokens consumed by acceptance judges, separate from worker usage.
    #[serde(default)]
    pub acceptance_usage: Usage,
    /// Distinct observed model names, in order of first use.
    #[serde(default)]
    pub served_models: Vec<String>,
    /// Identifier of the completed task.
    pub task_id: String,
    /// Terminal status.
    pub status: Status,
    /// Optional final model response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_text: Option<String>,
    /// Number of model calls made.
    pub turns: u32,
    /// Aggregate token usage.
    pub usage: Usage,
    /// Start timestamp in RFC 3339 UTC.
    pub started_at: String,
    /// End timestamp in RFC 3339 UTC.
    pub ended_at: String,
    /// Elapsed wall-clock milliseconds.
    pub wall_ms: u64,
    /// Optional failure description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorInfo>,
    /// Written files, relative to the workdir.
    #[serde(default)]
    pub files_written: Vec<PathBuf>,
}

/// Additional accounting for a single model reply. Token subsets never increase a budget.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResponseAccounting {
    /// True when the worker had to estimate usage instead of receiving counts.
    pub estimated: bool,
    /// Number of the prompt tokens served from cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
    /// Number of the completion tokens spent on reasoning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    /// Server-measured prefill time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_ms: Option<f64>,
    /// Server-measured decoding time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode_ms: Option<f64>,
}

/// One internally tagged line of a worker's events.jsonl.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerEvent {
    /// Worker began executing the task.
    Started {
        /// Event timestamp.
        ts: String,
        /// Task identifier.
        task_id: String,
        /// Worker identity.
        worker: WorkerInfo,
    },
    /// A model request was sent.
    ModelRequest {
        /// Event timestamp.
        ts: String,
        /// Task identifier.
        task_id: String,
        /// Model-call number.
        turn: u32,
        /// Number of messages in the request.
        messages: u32,
    },
    /// A model response was received.
    ModelResponse {
        /// Model reported by the response, if present.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        served_model: Option<String>,
        /// Event timestamp.
        ts: String,
        /// Task identifier.
        task_id: String,
        /// Model-call number.
        turn: u32,
        /// Tokens consumed by this response.
        usage: Usage,
        /// Optional per-response detail, absent on older ledgers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        accounting: Option<ResponseAccounting>,
        /// Model's reason for finishing.
        finish_reason: String,
        /// Request latency in milliseconds.
        latency_ms: u64,
    },
    /// A tool invocation began.
    ToolCall {
        /// Event timestamp.
        ts: String,
        /// Task identifier.
        task_id: String,
        /// Model-call number.
        turn: u32,
        /// Tool invoked.
        tool: ToolName,
        /// SHA-256 digest of the tool arguments.
        args_sha256: String,
    },
    /// A tool invocation finished.
    ToolResult {
        /// Event timestamp.
        ts: String,
        /// Task identifier.
        task_id: String,
        /// Model-call number.
        turn: u32,
        /// Tool invoked.
        tool: ToolName,
        /// Whether the tool succeeded.
        ok: bool,
        /// Size of the tool output in bytes.
        bytes: u64,
    },
    /// A requested tool was refused before execution.
    ToolRejected {
        /// Event timestamp.
        ts: String,
        /// Task identifier.
        task_id: String,
        /// Model-call number.
        turn: u32,
        /// Requested function name, including unknown names.
        name: String,
        /// Reason the kernel refused the call.
        reason: String,
    },
    /// The leaf told the model to write its declared outputs (write-deadline nudge).
    LeafNudge {
        /// Event timestamp.
        ts: String,
        /// Task identifier.
        task_id: String,
        /// Model-call number the nudge precedes.
        turn: u32,
        /// Nudge kind, snake_case (`write_deadline` or `forced_write`).
        kind: String,
        /// Threshold that fired, snake_case (for example `turns`, `wall_clock`, `final_turn`).
        trigger: String,
        /// Declared outputs not yet written, relative to the workdir.
        #[serde(default)]
        missing: Vec<std::path::PathBuf>,
    },
    /// Worker finished executing the task.
    Finished {
        /// Event timestamp.
        ts: String,
        /// Task identifier.
        task_id: String,
        /// Terminal status.
        status: Status,
    },
}

/// Identity of the process executing a task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerInfo {
    /// Worker implementation category.
    pub kind: WorkerKind,
    /// Worker version string.
    pub version: String,
    /// Worker process identifier.
    pub pid: u32,
    /// Worker host name.
    pub host: String,
}

/// Worker implementation category.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerKind {
    /// Native kernel leaf worker.
    Leaf,
    /// Python Hermes worker.
    Hermes,
    /// Other external worker implementation.
    External,
}

/// Receipt written next to result.json for each finished task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Receipt {
    /// Supervisor acceptance verdict.
    #[serde(default)]
    pub accepted: Option<bool>,
    /// Distinct observed model names from this attempt.
    #[serde(default)]
    pub served_models: Vec<String>,
    /// Schema identifier, conventionally hsk.receipt.v1.
    pub schema: String,
    /// Task identifier.
    pub task_id: String,
    /// Run identifier.
    pub run_id: String,
    /// Attempt number.
    pub attempt: u32,
    /// Worker identity.
    pub worker: WorkerInfo,
    /// Model route used.
    pub route: ModelRoute,
    /// SHA-256 digest of the canonical task specification.
    pub spec_sha256: String,
    /// SHA-256 digest of the canonical policy.
    pub policy_sha256: String,
    /// SHA-256 digest of the canonical result.
    pub result_sha256: String,
    /// Terminal status.
    pub status: Status,
    /// Worker exit code.
    pub exit_code: i32,
    /// Aggregate token usage.
    pub usage: Usage,
    /// Start timestamp in RFC 3339 UTC.
    pub started_at: String,
    /// End timestamp in RFC 3339 UTC.
    pub ended_at: String,
    /// Elapsed wall-clock milliseconds.
    pub wall_ms: u64,
}

/// One internally tagged line of the supervisor's run.jsonl ledger.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LedgerEntry {
    /// A run began.
    RunStarted {
        /// Monotonic per-run sequence number; zero for legacy records.
        #[serde(default)]
        seq: u64,
        /// Event timestamp.
        ts: String,
        /// Run identifier.
        run_id: String,
        /// Number of tasks in the run.
        tasks: u32,
        /// Maximum concurrent tasks.
        concurrency: u32,
        /// Execution mode.
        mode: String,
    },
    /// A task entered the queue.
    TaskQueued {
        /// Monotonic per-run sequence number; zero for legacy records.
        #[serde(default)]
        seq: u64,
        /// Event timestamp.
        ts: String,
        /// Run identifier.
        run_id: String,
        /// Task identifier.
        task_id: String,
    },
    /// A queued task is waiting for its route cooldown.
    TaskBlocked {
        /// Ledger sequence.
        #[serde(default)]
        seq: u64,
        /// Event timestamp.
        ts: String,
        /// Run identifier.
        run_id: String,
        /// Task identifier.
        task_id: String,
        /// Human-readable waiting reason.
        reason: String,
        /// Cooldown expiry as Unix milliseconds.
        until_ms: u64,
    },
    /// A task attempt began.
    TaskStarted {
        /// Monotonic per-run sequence number; zero for legacy records.
        #[serde(default)]
        seq: u64,
        /// Event timestamp.
        ts: String,
        /// Run identifier.
        run_id: String,
        /// Task identifier.
        task_id: String,
        /// Attempt number.
        attempt: u32,
    },
    /// A task attempt finished.
    TaskFinished {
        /// Supervisor acceptance verdict.
        #[serde(default)]
        accepted: Option<bool>,
        /// Monotonic per-run sequence number; zero for legacy records.
        #[serde(default)]
        seq: u64,
        /// Event timestamp.
        ts: String,
        /// Run identifier.
        run_id: String,
        /// Task identifier.
        task_id: String,
        /// Attempt number.
        attempt: u32,
        /// Terminal status.
        status: Status,
        /// Elapsed wall-clock milliseconds.
        wall_ms: u64,
    },
    /// A run finished.
    RunFinished {
        /// Monotonic per-run sequence number; zero for legacy records.
        #[serde(default)]
        seq: u64,
        /// Event timestamp.
        ts: String,
        /// Run identifier.
        run_id: String,
        /// Number of successful tasks.
        done: u32,
        /// Number of failed tasks.
        failed: u32,
        /// Elapsed wall-clock milliseconds.
        wall_ms: u64,
    },
}

impl LedgerEntry {
    /// Return the per-run sequence number (zero for legacy records).
    pub fn seq(&self) -> u64 {
        match self {
            Self::RunStarted { seq, .. }
            | Self::TaskQueued { seq, .. }
            | Self::TaskBlocked { seq, .. }
            | Self::TaskStarted { seq, .. }
            | Self::TaskFinished { seq, .. }
            | Self::RunFinished { seq, .. } => *seq,
        }
    }

    /// Set the sequence number at the ledger's single writer.
    pub fn set_seq(&mut self, value: u64) {
        match self {
            Self::RunStarted { seq, .. }
            | Self::TaskQueued { seq, .. }
            | Self::TaskBlocked { seq, .. }
            | Self::TaskStarted { seq, .. }
            | Self::TaskFinished { seq, .. }
            | Self::RunFinished { seq, .. } => *seq = value,
        }
    }
}

/// A task validation or specification decoding failure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Error)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SpecError {
    /// Identifier does not match the task identifier contract.
    #[error("id must contain 1–64 ASCII letters, digits, dots, underscores, or hyphens")]
    InvalidId,
    /// A route must name an exact model, never a cost class.
    #[error("route model must be an exact model id, not empty or a cost class: {id:?}")]
    InvalidModel {
        /// Rejected route value.
        id: String,
    },
    /// A dependency is malformed or refers to the task itself.
    #[error("invalid dependency id: {id}")]
    InvalidDependency {
        /// Rejected dependency identifier.
        id: String,
    },
    /// Prompt is empty or only whitespace.
    #[error("prompt must not be empty or whitespace")]
    EmptyPrompt,
    /// Model-call limit is zero.
    #[error("max_turns must be at least 1")]
    ZeroMaxTurns,
    /// Wall-clock limit is zero.
    #[error("wall_clock_secs must be at least 1")]
    ZeroWallClockSecs,
    /// Workdir is not absolute.
    #[error("workdir must be absolute")]
    WorkdirNotAbsolute,
    /// Workdir is missing or not a directory.
    #[error("workdir must be an existing directory")]
    WorkdirNotDirectory,
    /// Result file is absolute or contains a parent-directory component.
    #[error("result_file must be relative and must not contain '..'")]
    InvalidResultFile,
    /// JSON decoding failed.
    #[error("invalid JSON: {message}")]
    Json {
        /// Decoder error details.
        message: String,
    },
    /// TOML decoding failed.
    #[error("invalid TOML: {message}")]
    Toml {
        /// Decoder error details.
        message: String,
    },
}

impl TaskSpec {
    /// Validate identifiers, prompt, positive execution limits, and filesystem paths.
    pub fn validate(&self) -> Result<(), SpecError> {
        if self.id.is_empty()
            || self.id.starts_with(['.', '-'])
            || self.id.len() > 64
            || !self
                .id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
        {
            return Err(SpecError::InvalidId);
        }
        for id in &self.depends_on {
            if id == &self.id
                || id.is_empty()
                || id.len() > 64
                || id.starts_with(['.', '-'])
                || !id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
            {
                return Err(SpecError::InvalidDependency { id: id.clone() });
            }
        }
        if self.route.model.trim().is_empty()
            || matches!(
                self.route.model.trim().to_ascii_lowercase().as_str(),
                "free" | "paid" | "local" | "unknown"
            )
        {
            return Err(SpecError::InvalidModel {
                id: self.route.model.clone(),
            });
        }
        if self.prompt.trim().is_empty() {
            return Err(SpecError::EmptyPrompt);
        }
        if self.limits.max_turns == 0 {
            return Err(SpecError::ZeroMaxTurns);
        }
        if self.limits.wall_clock_secs == 0 {
            return Err(SpecError::ZeroWallClockSecs);
        }
        if self.workdir.to_str().is_none() {
            return Err(SpecError::Json {
                message: "workdir must be UTF-8".into(),
            });
        }
        if !self.workdir.is_absolute() {
            return Err(SpecError::WorkdirNotAbsolute);
        }
        if !self.workdir.is_dir() {
            return Err(SpecError::WorkdirNotDirectory);
        }
        if let Some(path) = &self.result_file
            && (path.to_str().is_none()
                || path.as_os_str().is_empty()
                || path == std::path::Path::new(".")
                || path.is_absolute()
                || path.components().any(|c| c == Component::ParentDir))
        {
            return Err(SpecError::InvalidResultFile);
        }
        for check in &self.accept {
            check.validate()?;
            if matches!(check, AcceptCheck::Review { .. }) {
                ReviewBrief::from_prompt(&self.prompt).map_err(|why| SpecError::Json {
                    message: why.into(),
                })?;
            }
        }
        Ok(())
    }

    /// Decode a JSON task specification and validate it.
    pub fn from_json_str(input: &str) -> Result<Self, SpecError> {
        let spec: Self = serde_json::from_str(input).map_err(|e| SpecError::Json {
            message: e.to_string(),
        })?;
        spec.validate()?;
        Ok(spec)
    }

    /// Decode a TOML task specification and validate it.
    pub fn from_toml_str(input: &str) -> Result<Self, SpecError> {
        let spec: Self = toml::from_str(input).map_err(|e| SpecError::Toml {
            message: e.to_string(),
        })?;
        spec.validate()?;
        Ok(spec)
    }
}

impl Policy {
    /// Decode a TOML policy, applying defaults for optional fields.
    pub fn from_toml_str(input: &str) -> Result<Self, SpecError> {
        toml::from_str(input).map_err(|e| SpecError::Toml {
            message: e.to_string(),
        })
    }
}

/// Serialize JSON with recursively sorted object keys and no insignificant whitespace.
///
/// # Panics
/// Panics if `value` cannot be represented as JSON (for example, a map with non-string keys).
pub fn canonical_json<T: Serialize>(value: &T) -> String {
    let mut value = match serde_json::to_value(value) {
        Ok(value) => value,
        Err(error) => panic!("canonical_json requires a JSON-serializable value: {error}"),
    };
    // Explicit sorting also works when another crate enables serde_json's preserve_order feature.
    value.sort_all_objects();
    value.to_string()
}

/// Compute a SHA-256 digest encoded as lowercase hexadecimal.
pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Return the current UTC time as RFC 3339 with exactly three fractional-second digits.
pub fn now_rfc3339() -> String {
    format_system_time(SystemTime::now())
}

fn format_system_time(time: SystemTime) -> String {
    let nanos = match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos() as i128,
        Err(error) => -(error.duration().as_nanos() as i128),
    };
    let millis = nanos.div_euclid(1_000_000);
    let seconds = millis.div_euclid(1000);
    let days = seconds.div_euclid(86400);
    let within_day = seconds.rem_euclid(86400);

    // Gregorian civil date conversion: March-based years split into 400-year eras.
    // Shift the Unix epoch to the civil epoch, then restore January/February at the end.
    let shifted_days = days + 719468;
    let era = shifted_days.div_euclid(146097);
    let day_of_era = shifted_days.rem_euclid(146097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36524 - day_of_era / 146096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let march_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * march_month + 2) / 5 + 1;
    let month = march_month + if march_month < 10 { 3 } else { -9 };
    year += i128::from(month <= 2);

    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        within_day / 3600,
        (within_day % 3600) / 60,
        within_day % 60,
        millis.rem_euclid(1000)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn known_epoch_dates() {
        for (seconds, expected) in [
            (0, "1970-01-01T00:00:00.123Z"),
            (86400, "1970-01-02T00:00:00.123Z"),
            (951782400, "2000-02-29T00:00:00.123Z"),
            (1709251199, "2024-02-29T23:59:59.123Z"),
            (4107542400, "2100-03-01T00:00:00.123Z"),
        ] {
            assert_eq!(
                format_system_time(UNIX_EPOCH + Duration::new(seconds, 123_456_789)),
                expected
            );
        }
        assert_eq!(format_system_time(UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            format_system_time(UNIX_EPOCH - Duration::from_millis(1)),
            "1969-12-31T23:59:59.999Z"
        );
        assert_eq!(
            format_system_time(UNIX_EPOCH - Duration::from_nanos(1)),
            "1969-12-31T23:59:59.999Z"
        );
        assert_eq!(
            format_system_time(UNIX_EPOCH - Duration::from_secs(2203891200)),
            "1900-03-01T00:00:00.000Z"
        );
    }
}
