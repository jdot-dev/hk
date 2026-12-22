use crate::SourceError;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Paths, polling intervals, backend timeouts and limits for all sources.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SourcesConfig {
    /// Root of kernel run directories.
    pub runs_root: PathBuf,
    /// Hermes home used for profiles and DAGs.
    pub hermes_home: PathBuf,
    /// Codex sessions root, containing YYYY/MM/DD directories.
    pub codex_sessions: PathBuf,
    /// Claude Code projects root, containing `<encoded-project>/<session>.jsonl`.
    pub claude_projects: PathBuf,
    /// OMP sessions root, containing `<encoded-cwd>/<session>.jsonl`.
    pub omp_sessions: PathBuf,
    /// Hermes profiles whose sessions are never listed or opened. Loaded lists are added to
    /// [`crate::visibility::DEFAULT_EXCLUSIONS`].
    pub hermes_exclude_profiles: Vec<String>,
    /// Directories searched recursively for SKILL.md.
    pub skill_dirs: Vec<PathBuf>,
    /// Explicitly included kanban boards.
    pub boards: Vec<String>,
    /// Boards never queried, even when included above. Loaded lists are added to
    /// [`crate::visibility::DEFAULT_EXCLUSIONS`].
    pub exclude_boards: Vec<String>,
    /// Owner-supplied case-insensitive prefixes for private structured names and path components.
    /// They are added to [`crate::visibility::DEFAULT_PRIVATE_PREFIXES`]; an empty or shorter list
    /// never removes a compiled default. Exact profile and board exclusions apply independently.
    pub private_prefixes: Vec<String>,
    /// The only way to drop the compiled prefix defaults: use `private_prefixes` alone.
    pub private_prefixes_replace_defaults: bool,
    /// The only way to drop the compiled board and profile exclusions when loading configuration.
    pub exclusions_replace_defaults: bool,
    /// tmux executable.
    pub tmux_program: String,
    /// Hermes executable.
    pub hermes_program: String,
    /// BM25 retrieval executable.
    pub qmd_program: String,
    /// Router base URL, with or without /v1.
    pub router_url: String,
    /// Name of the bearer credential environment variable (never the credential).
    pub router_key_env: String,
    /// Local OpenAI-compatible server, with or without /v1.
    pub local_url: String,
    /// Optional local bearer credential variable name.
    pub local_key_env: Option<String>,
    /// Maximum age of DAGs, Codex sessions and finished Fleet runs.
    pub max_age_days: u64,
    /// Only recently updated items can require attention.
    pub attention_window_hours: u64,
    /// Pinned route IDs, in display order.
    pub pinned_routes: Vec<String>,
    /// Maximum number of recent Codex files.
    pub codex_limit: usize,
    /// Codex sessions modified within this many days are listed.
    pub codex_days: u32,
    /// Start-day directories this many days back are searched for still-active Codex sessions.
    pub codex_lookback_days: u32,
    /// Recent activity threshold for Codex.
    pub codex_active_secs: u64,
    /// Maximum number of recent transcripts per agent session source (Claude, Hermes, OMP).
    pub agent_limit: usize,
    /// Agent session files modified within this many days are listed.
    pub agent_days: u32,
    /// Recent activity threshold for agent sessions.
    pub agent_active_secs: u64,
    /// Suggested agent session refresh interval.
    pub agent_interval_secs: u64,
    /// Recent activity threshold for tmux.
    pub tmux_active_secs: u64,
    /// General command timeout.
    pub command_timeout_secs: u64,
    /// Slow Hermes kanban command timeout.
    pub kanban_timeout_secs: u64,
    /// HTTP timeout.
    pub http_timeout_secs: u64,
    /// Suggested runs refresh interval.
    pub runs_interval_secs: u64,
    /// Suggested tmux refresh interval.
    pub tmux_interval_secs: u64,
    /// Suggested kanban refresh interval for a background thread.
    pub kanban_interval_secs: u64,
    /// Suggested Codex refresh interval.
    pub codex_interval_secs: u64,
    /// Suggested DAG refresh interval.
    pub dag_interval_secs: u64,
    /// Suggested catalog refresh interval.
    pub catalog_interval_secs: u64,
    /// Maximum retrieval hits requested.
    pub retrieval_limit: usize,
    /// Optional default retrieval collection.
    pub retrieval_collection: Option<String>,
    /// Snippet byte limit, capped at the contract's 600 bytes.
    pub snippet_max_bytes: usize,
    /// Maximum retained events per selected task.
    pub event_tail_limit: usize,
    /// llama-swap base URL whose `/running` endpoint lists loaded local models.
    pub llama_swap_url: String,
    /// Suggested local inference (llama-swap and GPU) refresh interval.
    pub local_ai_interval_secs: u64,
    /// Suggested Hermes cron refresh interval.
    pub cron_interval_secs: u64,
}
impl Default for SourcesConfig {
    fn default() -> Self {
        Self::for_home(std::path::Path::new("."))
    }
}
impl SourcesConfig {
    /// Construct source paths from an explicitly supplied home directory.
    pub fn for_home(home: &std::path::Path) -> Self {
        Self {
            runs_root: home.join(".local/state/hsk/runs"),
            hermes_home: home.join(".hermes"),
            codex_sessions: home.join(".codex/sessions"),
            claude_projects: home.join(".claude/projects"),
            omp_sessions: home.join(".omp/agent/sessions"),
            hermes_exclude_profiles: vec!["legal".into()],
            skill_dirs: vec![home.join("code/agent-skills"), home.join(".codex/skills")],
            boards: vec!["default".into()],
            exclude_boards: vec!["legal".into()],
            private_prefixes: vec![],
            private_prefixes_replace_defaults: false,
            exclusions_replace_defaults: false,
            tmux_program: "tmux".into(),
            hermes_program: "hermes".into(),
            qmd_program: "qmd".into(),
            router_url: "http://127.0.0.1:20128/v1".into(),
            router_key_env: "OMNIROUTE_API_KEY".into(),
            local_url: "http://127.0.0.1:9292/v1".into(),
            local_key_env: None,
            max_age_days: 3,
            attention_window_hours: 24,
            pinned_routes: vec![],
            codex_limit: 12,
            codex_days: 2,
            codex_lookback_days: 30,
            codex_active_secs: 120,
            agent_limit: 12,
            agent_days: 2,
            agent_active_secs: 120,
            agent_interval_secs: 10,
            tmux_active_secs: 60,
            command_timeout_secs: 10,
            kanban_timeout_secs: 30,
            http_timeout_secs: 15,
            runs_interval_secs: 1,
            tmux_interval_secs: 5,
            kanban_interval_secs: 30,
            codex_interval_secs: 10,
            dag_interval_secs: 10,
            catalog_interval_secs: 300,
            retrieval_limit: 10,
            retrieval_collection: None,
            snippet_max_bytes: 600,
            event_tail_limit: 200,
            llama_swap_url: "http://127.0.0.1:9292".into(),
            local_ai_interval_secs: 15,
            cron_interval_secs: 60,
        }
    }
}
impl SourcesConfig {
    /// Overlay the sources section of a TUI config without loading or modifying other settings.
    pub fn with_tui_sources(self, input: &str) -> Result<Self, SourceError> {
        let invalid = || SourceError::Decode("HK source config");
        let doc: toml::Table = toml::from_str(input).map_err(|_| invalid())?;
        let Some(settings) = doc.get("sources") else {
            return Ok(self);
        };
        let mut values = toml::Table::try_from(&self).map_err(|_| invalid())?;
        values.extend(settings.as_table().ok_or_else(invalid)?.clone());
        toml::Value::Table(values)
            .try_into()
            .map(Self::with_default_exclusions)
            .map_err(|_| invalid())
    }
    /// Add the compiled board and profile exclusions to loaded lists, so that loading a
    /// configuration never reduces protection unless `exclusions_replace_defaults` is set.
    pub fn with_default_exclusions(mut self) -> Self {
        if !self.exclusions_replace_defaults {
            for list in [&mut self.hermes_exclude_profiles, &mut self.exclude_boards] {
                crate::visibility::add_defaults(list, &crate::visibility::DEFAULT_EXCLUSIONS);
            }
        }
        self
    }
    /// Decode TOML, filling omitted values from defaults without accessing source files.
    pub fn from_toml(input: &str) -> Result<Self, SourceError> {
        toml::from_str(input)
            .map(Self::with_default_exclusions)
            .map_err(|_| SourceError::Decode("sources config"))
    }
    /// Serialize configuration; it contains credential names only.
    pub fn to_toml(&self) -> Result<String, SourceError> {
        toml::to_string_pretty(self).map_err(|_| SourceError::Decode("sources config"))
    }
}
