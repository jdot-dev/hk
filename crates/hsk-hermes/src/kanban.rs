//! Typed cards from the Hermes kanban JSON list command.

use serde::{Deserialize, Deserializer};
use serde_json::Value;
use thiserror::Error;

/// A card status, preserving future values without interpreting run outcomes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardStatus {
    /// Awaiting triage.
    Triage,
    /// In the backlog.
    Backlog,
    /// To be done.
    Todo,
    /// Scheduled for later.
    Scheduled,
    /// Ready for dispatch.
    Ready,
    /// Currently running.
    Running,
    /// Awaiting review.
    Review,
    /// Blocked on a dependency.
    Blocked,
    /// Finished.
    Done,
    /// Archived.
    Archived,
    /// A status not listed in the current contract.
    Other(String),
}

impl From<String> for CardStatus {
    fn from(status: String) -> Self {
        match status.as_str() {
            "triage" => Self::Triage,
            "backlog" => Self::Backlog,
            "todo" => Self::Todo,
            "scheduled" => Self::Scheduled,
            "ready" => Self::Ready,
            "running" => Self::Running,
            "review" => Self::Review,
            "blocked" => Self::Blocked,
            "done" => Self::Done,
            "archived" => Self::Archived,
            _ => Self::Other(status),
        }
    }
}

impl<'de> Deserialize<'de> for CardStatus {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self::from)
    }
}

/// One card, with missing or nullable fields represented by `None`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct KanbanCard {
    /// Card identifier.
    #[serde(default, deserialize_with = "crate::stream::optional")]
    pub id: Option<String>,
    /// Card title.
    #[serde(default, deserialize_with = "crate::stream::optional")]
    pub title: Option<String>,
    /// Card description.
    #[serde(default, deserialize_with = "crate::stream::optional")]
    pub body: Option<String>,
    /// Assigned profile.
    #[serde(default, deserialize_with = "crate::stream::optional")]
    pub assignee: Option<String>,
    /// Current card status.
    #[serde(default, deserialize_with = "crate::stream::optional")]
    pub status: Option<CardStatus>,
    /// Numeric priority.
    #[serde(default, deserialize_with = "crate::stream::optional")]
    pub priority: Option<f64>,
    /// Tenant identifier.
    #[serde(default, deserialize_with = "crate::stream::optional")]
    pub tenant: Option<String>,
    /// Workspace kind.
    #[serde(default, deserialize_with = "crate::stream::optional")]
    pub workspace_kind: Option<String>,
    /// Workspace path as emitted by Hermes.
    #[serde(default, deserialize_with = "crate::stream::optional")]
    pub workspace_path: Option<String>,
    /// Optional branch name.
    #[serde(default, deserialize_with = "crate::stream::optional")]
    pub branch_name: Option<String>,
    /// Optional project identifier.
    #[serde(default, deserialize_with = "crate::stream::optional")]
    pub project_id: Option<String>,
    /// Creator identifier.
    #[serde(default, deserialize_with = "crate::stream::optional")]
    pub created_by: Option<String>,
    /// Creation time in integer epoch seconds.
    #[serde(default, deserialize_with = "crate::stream::integer")]
    pub created_at: Option<i64>,
    /// Start time in integer epoch seconds.
    #[serde(default, deserialize_with = "crate::stream::integer")]
    pub started_at: Option<i64>,
    /// Completion time in integer epoch seconds.
    #[serde(default, deserialize_with = "crate::stream::integer")]
    pub completed_at: Option<i64>,
    /// Result text.
    #[serde(default, deserialize_with = "crate::stream::optional")]
    pub result: Option<String>,
    /// Skill entries, whose element schema is not specified by Hermes.
    #[serde(default, deserialize_with = "crate::stream::optional")]
    pub skills: Option<Vec<Value>>,
    /// Maximum runtime in seconds.
    #[serde(default, deserialize_with = "crate::stream::optional")]
    pub max_runtime_seconds: Option<f64>,
    /// Maximum number of retries.
    #[serde(default, deserialize_with = "crate::stream::integer")]
    pub max_retries: Option<u64>,
    /// Optional model override.
    #[serde(default, deserialize_with = "crate::stream::optional")]
    pub model_override: Option<String>,
    /// Optional provider override.
    #[serde(default, deserialize_with = "crate::stream::optional")]
    pub provider_override: Option<String>,
    /// Session identifier.
    #[serde(default, deserialize_with = "crate::stream::optional")]
    pub session_id: Option<String>,
    /// Workflow template identifier.
    #[serde(default, deserialize_with = "crate::stream::optional")]
    pub workflow_template_id: Option<String>,
    /// Current workflow step.
    #[serde(default, deserialize_with = "crate::stream::optional")]
    pub current_step_key: Option<String>,
    /// Completion contract text.
    #[serde(default, deserialize_with = "crate::stream::optional")]
    pub completion_contract: Option<String>,
    /// Last failure message.
    #[serde(default, deserialize_with = "crate::stream::optional")]
    pub last_failure_error: Option<String>,
}

/// A JSON list was absent or could not be decoded.
#[derive(Debug, Error)]
pub enum ParseListError {
    /// No line began with a JSON array.
    #[error("no kanban JSON array found")]
    MissingArray,
    /// An array candidate failed typed JSON decoding.
    #[error("invalid kanban JSON array: {0}")]
    Json(#[source] serde_json::Error),
}

/// Parse a JSON array after leading noise lines, including bracket-prefixed warnings.
pub fn parse_list(input: &str) -> Result<Vec<KanbanCard>, ParseListError> {
    let mut offset = 0;
    let mut last_error = None;
    for line in input.split_inclusive('\n') {
        if line.trim_start().starts_with('[') {
            match Vec::<KanbanCard>::deserialize(&mut serde_json::Deserializer::from_str(
                &input[offset..],
            )) {
                Ok(cards) => return Ok(cards),
                Err(error) => last_error = Some(error),
            }
        }
        offset += line.len();
    }
    Err(last_error.map_or(ParseListError::MissingArray, ParseListError::Json))
}
