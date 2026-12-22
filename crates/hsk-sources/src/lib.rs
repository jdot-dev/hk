//! Synchronous, injected, read-only sources for the fleet screen.
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod agent_sessions;
pub mod backend;
pub mod boards;
pub mod claude;
pub mod codex;
mod config;
pub mod cron;
pub mod hermes_sessions;
pub mod kanban;
pub mod local_ai;
pub mod omh_dag;
pub mod omp;
pub mod quota;
pub mod retrieval;
pub mod routes;
pub mod runs;
pub mod skills;
pub mod tmux;
mod util;
pub mod visibility;

/// Hermes profile discovery, preserving its existing discovery contract.
pub mod profiles {
    pub use hsk_hermes::profile::{Discovery, ProfileEntry, ProfileError, discover};

    /// Cached snapshot adapter around the re-exported profile discovery function.
    #[derive(Debug, Default)]
    pub struct ProfilesReader {
        snapshot: crate::SourceSnapshot<ProfileEntry>,
    }
    impl ProfilesReader {
        /// Cached usable profiles without I/O.
        pub fn items(&self) -> &[ProfileEntry] {
            &self.snapshot.items
        }
        /// Discover profiles beneath an explicit home, retaining old rows on I/O failure.
        ///
        /// Private profiles under the default policy are omitted; see [`Self::refresh_visible`].
        pub fn refresh(
            &mut self,
            home: &std::path::Path,
            now: u64,
        ) -> crate::SourceSnapshot<ProfileEntry> {
            self.refresh_with(home, &crate::visibility::Visibility::default(), now)
        }
        /// Discover profiles, omitting private names under `config`'s policy from the catalog
        /// and from the skipped count. Explicit exclusions remain the caller's decision.
        pub fn refresh_visible(
            &mut self,
            home: &std::path::Path,
            config: &crate::SourcesConfig,
            now: u64,
        ) -> crate::SourceSnapshot<ProfileEntry> {
            self.refresh_with(home, &crate::visibility::Visibility::new(config), now)
        }
        fn refresh_with(
            &mut self,
            home: &std::path::Path,
            visibility: &crate::visibility::Visibility,
            now: u64,
        ) -> crate::SourceSnapshot<ProfileEntry> {
            let discovery = discover(home);
            let public = |p: &ProfileEntry| !visibility.is_private(&p.name);
            let skipped = discovery
                .skipped
                .iter()
                .filter(|p| !visibility.is_private(&p.name))
                .count();
            let errors = discovery
                .errors
                .iter()
                .filter(|error| {
                    let path = match error {
                        ProfileError::Io { path, .. } | ProfileError::InvalidYaml { path } => path,
                    };
                    !visibility.is_private_path(path)
                })
                .count();
            if errors == 0 {
                self.snapshot = crate::SourceSnapshot {
                    items: discovery.profiles.into_iter().filter(public).collect(),
                    skipped: skipped.min(u32::MAX as usize) as u32,
                    error: None,
                    fetched_ms: now,
                };
            } else {
                self.snapshot.failed("profile discovery I/O failure", now);
                self.snapshot.items.retain(public);
                self.snapshot.skipped =
                    skipped.saturating_add(errors).min(u32::MAX as usize) as u32;
            }
            self.snapshot.clone()
        }
    }
}

pub use agent_sessions::AgentSession;
pub use backend::{
    CommandOutput, CommandRunner, Environment, FakeCommandRunner, FakeHttpGet, HttpGet,
    RealCommandRunner, RealHttpGet, SourceError,
};
pub use claude::ClaudeReader;
pub use config::SourcesConfig;
pub use cron::CronReader;
pub use hermes_sessions::HermesSessionsReader;
pub use local_ai::LocalAiReader;
pub use omp::OmpReader;
use serde::{Deserialize, Serialize};
pub use visibility::{Origin, Visibility};

/// Origin of an item in the fleet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    /// A kernel run.
    HskRun,
    /// A kernel task.
    HskTask,
    /// A tmux pane.
    Tmux,
    /// A kanban card.
    Kanban,
    /// A Codex rollout.
    Codex,
    /// An OMH DAG or node.
    OmhDag,
    /// A Claude Code session transcript.
    Claude,
    /// A Hermes session transcript.
    Hermes,
    /// An OMP session transcript.
    Omp,
    /// A scheduled Hermes cron job.
    Cron,
    /// A local inference model served by llama-swap.
    LocalAi,
}

/// State inferred from structured source records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemState {
    /// Active work.
    Running,
    /// Awaiting dispatch.
    Waiting,
    /// A dependency or other blocker prevents progress.
    Blocked,
    /// Owner review is required.
    NeedsYou,
    /// Successfully finished.
    Done,
    /// Unsuccessful completion or dead supervisor.
    Failed,
    /// Explicitly cancelled.
    Cancelled,
    /// No recent activity.
    Idle,
    /// Unrecognized or insufficient state.
    Unknown,
}

/// A stable row in the fleet view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetItem {
    /// Model selections and observations recorded in Hermes or OMP session metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_evidence: Option<Box<agent_sessions::ModelEvidence>>,
    /// Source-qualified unique identifier.
    pub key: String,
    /// Origin of the row.
    pub source: SourceKind,
    /// Display title.
    pub title: String,
    /// Current inferred state.
    pub state: ItemState,
    /// One line of supporting context.
    pub detail: String,
    /// Epoch milliseconds, or zero if unavailable.
    pub updated_ms: u64,
    /// Reason owner attention is required.
    pub attention: Option<String>,
    /// Shell-quoted command to open the source, never executed by a reader.
    pub open_hint: Option<String>,
    /// Source-qualified parent key.
    pub parent: Option<String>,
    /// Structured identity and ownership; empty when unknown and omitted from JSON then.
    #[serde(default, skip_serializing_if = "Origin::is_empty")]
    pub origin: Origin,
}

/// Refresh results; failures retain the reader's previous successful items.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceSnapshot<T = FleetItem> {
    /// Current items, including retained stale items on failure.
    pub items: Vec<T>,
    /// Malformed or unreadable records encountered by this refresh.
    pub skipped: u32,
    /// Source-level failure, if any (not raw external output).
    pub error: Option<String>,
    /// Caller-provided epoch milliseconds of this refresh attempt.
    pub fetched_ms: u64,
}
impl<T> Default for SourceSnapshot<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            skipped: 0,
            error: None,
            fetched_ms: 0,
        }
    }
}
impl<T> SourceSnapshot<T> {
    pub(crate) fn failed(&mut self, error: impl ToString, now: u64) {
        self.error = Some(error.to_string());
        self.skipped = 0;
        self.fetched_ms = now;
    }
}

/// Sort by required attention, then newest first, with stable keys breaking ties.
pub fn attention_first(items: &mut [FleetItem]) {
    fn rank(state: ItemState) -> u8 {
        match state {
            ItemState::NeedsYou => 0,
            ItemState::Failed => 1,
            ItemState::Blocked => 2,
            ItemState::Running => 3,
            ItemState::Waiting => 4,
            ItemState::Idle => 5,
            ItemState::Done => 6,
            ItemState::Cancelled => 7,
            ItemState::Unknown => 8,
        }
    }
    items.sort_by(|a, b| {
        rank(a.state)
            .cmp(&rank(b.state))
            .then_with(|| b.updated_ms.cmp(&a.updated_ms))
            .then_with(|| a.key.cmp(&b.key))
    });
}
