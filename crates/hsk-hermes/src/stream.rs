//! Line-oriented Hermes stdout records and whole-stream summaries.

use std::io::BufRead;

use serde::{Deserialize, Deserializer, de::Error as _};
use serde_json::{Map, Value};

pub(crate) fn optional<'de, D: Deserializer<'de>, T: serde::de::DeserializeOwned>(
    d: D,
) -> Result<Option<T>, D::Error> {
    let value = Value::deserialize(d)?;
    Ok(if value.is_null() {
        None
    } else {
        serde_json::from_value(value).ok()
    })
}
pub(crate) fn integer<'de, D: Deserializer<'de>, T: serde::de::DeserializeOwned>(
    d: D,
) -> Result<Option<T>, D::Error> {
    let v = Value::deserialize(d)?;
    if let Ok(n) = serde_json::from_value(v.clone()) {
        return Ok(Some(n));
    }
    let converted = v.as_f64().filter(|n| n.is_finite()).and_then(|n| {
        // Preserve range checks in serde rather than saturating casts.
        serde_json::from_str::<Value>(&format!("{:.0}", n.trunc())).ok()
    });
    Ok(converted.and_then(|v| serde_json::from_value(v).ok()))
}
fn error_text<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let v = Value::deserialize(d)?;
    Ok(if v.is_null() {
        None
    } else {
        Some(
            v.as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| v.to_string()),
        )
    })
}

/// Token counts reported by Hermes, with absent counters left unknown.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Tokens {
    /// Input token count.
    #[serde(default, deserialize_with = "integer")]
    pub input: Option<u64>,
    /// Output token count.
    #[serde(default, deserialize_with = "integer")]
    pub output: Option<u64>,
    /// Total token count.
    #[serde(default, deserialize_with = "integer")]
    pub total: Option<u64>,
    /// Tokens read from cache.
    #[serde(default, deserialize_with = "integer")]
    pub cache_read: Option<u64>,
    /// Tokens written to cache.
    #[serde(default, deserialize_with = "integer")]
    pub cache_write: Option<u64>,
}

/// Session initialization metadata.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SystemRecord {
    /// Epoch milliseconds.
    #[serde(default, deserialize_with = "integer")]
    pub timestamp: Option<i64>,
    /// System event subtype, normally `init`.
    #[serde(default, deserialize_with = "optional")]
    pub subtype: Option<String>,
    /// Model name or router alias.
    #[serde(default, deserialize_with = "optional")]
    pub model: Option<String>,
    /// Session identifier.
    #[serde(default, deserialize_with = "optional")]
    pub session_id: Option<String>,
}

/// An incremental text event.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TextRecord {
    /// Epoch milliseconds.
    #[serde(default, deserialize_with = "integer")]
    pub timestamp: Option<i64>,
    /// Incremental text.
    #[serde(default, deserialize_with = "optional")]
    pub text: Option<String>,
}

/// A tool invocation.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ToolUseRecord {
    /// Epoch milliseconds.
    #[serde(default, deserialize_with = "integer")]
    pub timestamp: Option<i64>,
    /// Tool name.
    #[serde(default, deserialize_with = "optional")]
    pub name: Option<String>,
    /// Optional invocation identifier.
    #[serde(default, deserialize_with = "optional")]
    pub tool_call_id: Option<String>,
    /// Arbitrary JSON input, when present.
    #[serde(default, deserialize_with = "optional")]
    pub input: Option<Value>,
}

/// A tool response.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ToolResultRecord {
    /// Epoch milliseconds.
    #[serde(default, deserialize_with = "integer")]
    pub timestamp: Option<i64>,
    /// Tool name.
    #[serde(default, deserialize_with = "optional")]
    pub name: Option<String>,
    /// Optional invocation identifier.
    #[serde(default, deserialize_with = "optional")]
    pub tool_call_id: Option<String>,
    /// Tool output as emitted by Hermes.
    #[serde(default, deserialize_with = "optional")]
    pub output: Option<String>,
    /// Tool wall time in milliseconds.
    #[serde(default, deserialize_with = "optional")]
    pub duration_ms: Option<f64>,
    /// Whether the tool reported an error.
    #[serde(default, deserialize_with = "optional")]
    pub is_error: Option<bool>,
}

/// The authoritative result of a session.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ResultRecord {
    /// Epoch milliseconds.
    #[serde(default, deserialize_with = "integer")]
    pub timestamp: Option<i64>,
    /// Session identifier.
    #[serde(default, deserialize_with = "optional")]
    pub session_id: Option<String>,
    /// Hermes exit code.
    #[serde(default, deserialize_with = "integer")]
    pub exit_code: Option<i32>,
    /// Final response text.
    #[serde(default, deserialize_with = "optional")]
    pub text: Option<String>,
    /// Token usage, when supplied.
    #[serde(default, deserialize_with = "optional")]
    pub tokens: Option<Tokens>,
    /// Session wall time in milliseconds.
    #[serde(default, deserialize_with = "optional")]
    pub duration_ms: Option<f64>,
    /// Error message, when supplied.
    #[serde(default, deserialize_with = "error_text")]
    pub error: Option<String>,
}

/// A record selected by its JSON `type`, retaining unrecognized event payloads.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamRecord {
    /// Session metadata (`system`).
    System(SystemRecord),
    /// Incremental text (`text`).
    Text(TextRecord),
    /// Tool invocation (`tool_use`).
    ToolUse(ToolUseRecord),
    /// Tool response (`tool_result`).
    ToolResult(ToolResultRecord),
    /// Final session result (`result`).
    Result(ResultRecord),
    /// An event added by a newer Hermes version.
    Other {
        /// Original `type` string.
        record_type: String,
        /// All other fields of the unknown record.
        fields: Map<String, Value>,
    },
}

impl<'de> Deserialize<'de> for StreamRecord {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut fields = Map::<String, Value>::deserialize(deserializer)?;
        let record_type = fields
            .remove("type")
            .and_then(|value| value.as_str().map(str::to_owned))
            .ok_or_else(|| D::Error::custom("record requires a string type"))?;
        let value = Value::Object(fields);
        match record_type.as_str() {
            "system" => serde_json::from_value(value).map(Self::System),
            "text" => serde_json::from_value(value).map(Self::Text),
            "tool_use" => serde_json::from_value(value).map(Self::ToolUse),
            "tool_result" => serde_json::from_value(value).map(Self::ToolResult),
            "result" => serde_json::from_value(value).map(Self::Result),
            _ => {
                let Value::Object(fields) = value else {
                    unreachable!("value was just constructed as an object")
                };
                return Ok(Self::Other {
                    record_type,
                    fields,
                });
            }
        }
        .map_err(D::Error::custom)
    }
}

/// Parse a record, returning `None` for noise or malformed known records.
pub fn parse_line(line: &str) -> Option<StreamRecord> {
    serde_json::from_str(line).ok()
}

/// Summary using the last result; absent result fields remain unknown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamOutcome {
    /// Last result's session ID, falling back to initialization metadata.
    pub session_id: Option<String>,
    /// Last supplied system model.
    pub model: Option<String>,
    /// Last result's text; incremental text is not promoted to a final result.
    pub final_text: Option<String>,
    /// Last result's exit code.
    pub exit_code: Option<i32>,
    /// Last result's token usage.
    pub tokens: Option<Tokens>,
    /// Last result's error, or a stream read error (appended if both occur).
    pub error: Option<String>,
    /// Tool invocation records, saturating at `u32::MAX`.
    pub tool_calls: u32,
    /// Recognized and unknown records, saturating at `u32::MAX`.
    pub records: u32,
    /// Unparseable lines, saturating at `u32::MAX`.
    pub noise_lines: u32,
}

/// Consume stdout without retaining records; I/O failures are reported in `error`.
pub fn collect(mut reader: impl BufRead) -> StreamOutcome {
    let mut outcome = StreamOutcome::default();
    let mut system_session = None;
    let mut result_session = None;
    loop {
        let line = match bounded_line(&mut reader) {
            Ok(None) => break,
            Ok(Some(line)) => line,
            Err(error) => {
                let message = format!("stdout read failed: {error}");
                outcome.error = Some(match outcome.error {
                    Some(previous) => format!("{previous}; {message}"),
                    None => message,
                });
                break;
            }
        };
        let Some(record) = line
            .as_deref()
            .and_then(|b| std::str::from_utf8(b).ok())
            .and_then(parse_line)
        else {
            outcome.noise_lines = outcome.noise_lines.saturating_add(1);
            continue;
        };
        outcome.records = outcome.records.saturating_add(1);
        match record {
            StreamRecord::System(system) => {
                if system.model.is_some() {
                    outcome.model = system.model;
                }
                if system.session_id.is_some() {
                    system_session = system.session_id;
                }
            }
            StreamRecord::ToolUse(_) => {
                outcome.tool_calls = outcome.tool_calls.saturating_add(1);
            }
            StreamRecord::Result(result) => {
                result_session = result.session_id;
                outcome.final_text = result.text;
                outcome.exit_code = result.exit_code;
                outcome.tokens = result.tokens;
                outcome.error = result.error;
            }
            _ => {}
        }
    }
    outcome.session_id = result_session.or(system_session);
    outcome
}

// None is EOF; Some(None) is one oversized noise line. Never buffer its excess.
fn bounded_line(reader: &mut impl BufRead) -> std::io::Result<Option<Option<Vec<u8>>>> {
    const CAP: usize = 8 * 1024 * 1024;
    let mut line = Vec::new();
    let mut oversized = false;
    let mut any = false;
    loop {
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            return Ok(any.then_some((!oversized).then_some(line)));
        }
        any = true;
        let n = bytes
            .iter()
            .position(|b| *b == b'\n')
            .map_or(bytes.len(), |n| n + 1);
        let end = bytes[n - 1] == b'\n';
        if !oversized {
            if line.len() + n > CAP {
                oversized = true;
                line.clear();
            } else {
                line.extend_from_slice(&bytes[..n]);
            }
        }
        reader.consume(n);
        if end {
            return Ok(Some((!oversized).then_some(line)));
        }
    }
}
