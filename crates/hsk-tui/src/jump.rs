//! Jump from a fleet row to its tmux pane.
//!
//! A row leads to a pane when it is a tmux pane, when its `open_hint` is a tmux
//! `switch-client` command, or when it is an agent session whose recorded working directory
//! is the current directory of exactly one known pane. Targets are validated before they are
//! shown or run, and the switch itself goes through the injected command runner as an argument
//! vector, never through a shell.
use crate::{
    Config,
    app::{App, Effect, Source},
    needs::sanitize,
    widgets as w,
};
use hsk_sources::{CommandRunner, FleetItem, ItemState, SourceKind};
use ratatui::{
    Frame,
    layout::Rect,
    text::{Line, Span},
};
use std::time::Duration;

/// Longest tmux target accepted.
const TARGET_LIMIT: usize = 256;
const HINT_PREFIX: &str = "tmux switch-client -t ";

/// Where Enter on a fleet row can lead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Jump {
    /// The row has no connection to tmux.
    NotApplicable,
    /// A validated pane target; `matched` when it was found through the session's directory.
    Target { target: String, matched: bool },
    /// The row names a target with characters outside the accepted set.
    Invalid(String),
    /// A session row whose working directory is not the current directory of any known pane.
    NoMatch,
    /// A session row whose working directory is shared by this many panes.
    Ambiguous(usize),
}

/// True for targets matching `^[A-Za-z0-9_.:@%-]+$`, bounded in length.
pub(crate) fn valid_target(target: &str) -> bool {
    !target.is_empty()
        && target.len() <= TARGET_LIMIT
        && target
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:@%-".contains(&b))
}

/// The target named by a `tmux switch-client -t <target>` hint, with one layer of quotes removed.
fn hint_target(hint: &str) -> Option<String> {
    let rest = hint.strip_prefix(HINT_PREFIX)?.trim();
    let rest = rest
        .strip_prefix('\'')
        .and_then(|r| r.strip_suffix('\''))
        .unwrap_or(rest);
    Some(rest.to_owned())
}

fn directory(path: &str) -> Option<&str> {
    let path = path.trim();
    if !path.starts_with('/') {
        return None;
    }
    let trimmed = path.trim_end_matches('/');
    Some(if trimmed.is_empty() { "/" } else { trimmed })
}

/// The exact command shown to the owner; the target is already validated.
pub(crate) fn command_text(target: &str) -> String {
    format!("{HINT_PREFIX}{target}")
}

/// Run `tmux switch-client -t <target>` through the injected runner; errors are display text.
pub(crate) fn switch(
    runner: &dyn CommandRunner,
    config: &Config,
    target: &str,
) -> Result<(), String> {
    if !valid_target(target) {
        return Err(refusal(target));
    }
    if !config.runtime.in_tmux {
        return Err(format!("Not inside tmux; run: {}", command_text(target)));
    }
    let output = runner
        .run(
            &config.sources.tmux_program,
            &["switch-client", "-t", target],
            Duration::from_secs(config.sources.command_timeout_secs),
        )
        .map_err(|e| format!("tmux switch-client failed: {e}"))?;
    if output.status != 0 {
        let stderr = sanitize(&String::from_utf8_lossy(&output.stderr), 160);
        return Err(if stderr.is_empty() {
            format!("tmux switch-client failed: exit status {}", output.status)
        } else {
            format!("tmux switch-client failed: {stderr}")
        });
    }
    Ok(())
}

fn refusal(target: &str) -> String {
    format!(
        "Refused tmux target {:?}: only letters, digits and _ . : @ % - are accepted",
        sanitize(target, 60)
    )
}

impl App {
    /// Resolve where Enter on `item` can lead, from fields the fleet rows already carry.
    pub(crate) fn jump(&self, item: &FleetItem) -> Jump {
        let explicit = (item.source == SourceKind::Tmux)
            .then(|| item.key.strip_prefix("tmux:").map(str::to_owned))
            .flatten()
            .or_else(|| item.open_hint.as_deref().and_then(hint_target));
        if let Some(target) = explicit {
            return if valid_target(&target) {
                Jump::Target {
                    target,
                    matched: false,
                }
            } else {
                Jump::Invalid(target)
            };
        }
        if !matches!(
            item.source,
            SourceKind::Codex | SourceKind::Claude | SourceKind::Hermes | SourceKind::Omp
        ) {
            return Jump::NotApplicable;
        }
        let Some(cwd) = item.origin.project.as_deref().and_then(directory) else {
            return Jump::NotApplicable;
        };
        let mut panes = self
            .fleet
            .get(&Source::Tmux)
            .into_iter()
            .flatten()
            .filter(|pane| pane.origin.project.as_deref().and_then(directory) == Some(cwd))
            .filter_map(|pane| pane.key.strip_prefix("tmux:"))
            .filter(|target| valid_target(target));
        match (panes.next(), panes.count()) {
            (None, _) => Jump::NoMatch,
            (Some(target), 0) => Jump::Target {
                target: target.to_owned(),
                matched: true,
            },
            (Some(_), more) => Jump::Ambiguous(more + 1),
        }
    }
    /// Enter on the selected Fleet row: switch tmux when possible, otherwise explain.
    pub(crate) fn open_selected(&mut self) -> Vec<Effect> {
        let Some(item) = self.visible.get(self.selected).cloned() else {
            return vec![];
        };
        let fallback = || {
            item.open_hint
                .clone()
                .unwrap_or_else(|| item.detail.clone())
        };
        match self.jump(&item) {
            Jump::Target { target, .. } if self.config.runtime.in_tmux => {
                self.notice = format!("Switching to tmux pane {target}");
                return vec![Effect::OpenTmux(target)];
            }
            Jump::Target { target, .. } => {
                self.notice = format!("Not inside tmux; run: {}", command_text(&target));
            }
            Jump::Invalid(target) => self.notice = refusal(&target),
            Jump::NoMatch => {
                self.notice = item
                    .open_hint
                    .clone()
                    .unwrap_or_else(|| NO_MATCH.to_owned());
            }
            Jump::Ambiguous(count) => {
                self.notice = item.open_hint.clone().unwrap_or_else(|| ambiguous(count));
            }
            Jump::NotApplicable => self.notice = fallback(),
        }
        vec![]
    }
}

const NO_MATCH: &str = "No tmux pane is in this session's working directory";
fn ambiguous(count: usize) -> String {
    format!("{count} tmux panes share this session's working directory; not switching")
}

/// The detail pane's tmux line for rows whose jump is not already shown as their open hint.
pub(crate) fn detail_line(frame: &mut Frame<'_>, area: Rect, app: &App, item: &FleetItem) {
    let t = &app.theme;
    let (label, text, style) = match app.jump(item) {
        Jump::Target {
            target,
            matched: true,
        } => ("enter ", command_text(&target), t.accent()),
        Jump::Invalid(target) => ("tmux  ", refusal(&target), t.state(ItemState::Failed)),
        Jump::NoMatch => (
            "tmux  ",
            "no pane is in this session's directory".to_owned(),
            t.dim(),
        ),
        Jump::Ambiguous(count) => (
            "tmux  ",
            format!("{count} panes share this directory; enter does nothing"),
            t.dim(),
        ),
        Jump::Target { matched: false, .. } | Jump::NotApplicable => return,
    };
    // The open hint, when present, owns the last row; this line sits directly above it.
    let row = area
        .height
        .saturating_sub(if item.open_hint.is_some() { 2 } else { 1 });
    w::line(
        frame,
        area,
        row,
        Line::from(vec![
            Span::styled(label, style),
            Span::styled(t.fit(&text, area.width.saturating_sub(6) as usize), style),
        ]),
    );
}
