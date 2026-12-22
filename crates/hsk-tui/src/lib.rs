//! A message-driven fleet cockpit; external effects never run during rendering.
#![forbid(unsafe_code)]
#![warn(missing_docs)]
mod app;
mod attention;
mod catalogs;
/// Shared composer operations for interactive and headless clients.
pub mod composer;
mod config;
mod controls;
/// Detached dispatch and identity-checked cancellation, with injectable backends.
pub mod dispatch;
mod forms;
mod graph;
mod input;
mod jump;
mod needs;
mod pointer;
mod quota_ui;
mod render;
mod run_ui;
mod snapshot;
/// Read-only project monitor for Free Swarm sessions.
pub mod swarm;
mod theme;
mod widgets;
pub use snapshot::{SnapshotOptions, demo_text, export_html};
mod runtime;
mod terminal;

pub use config::{Config, RuntimeConfig};
pub use runtime::{StartScreen, run, run_sized, run_with_screen, run_with_style};

/// Typed setup, persistence, or terminal failure.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Operating-system failure, without file contents.
    #[error("TUI I/O: {0}")]
    Io(#[from] std::io::Error),
    /// Invalid configuration; parser text is discarded to protect environment values.
    #[error("invalid TUI configuration")]
    Config,
    /// Invalid task or launch request.
    #[error("{0}")]
    Invalid(String),
    /// JSON serialization failure.
    #[error("JSON encoding: {0}")]
    Json(#[from] serde_json::Error),
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod style_tests;

#[cfg(test)]
mod needs_tests;

#[cfg(test)]
mod attention_tests;

#[cfg(test)]
mod ux_tests;

#[cfg(test)]
mod form_tests;
