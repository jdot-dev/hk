//! Structured tmux pane metadata, including each pane's current directory; pane contents are
//! never read.
use crate::{
    CommandRunner, FleetItem, ItemState, SourceKind, SourceSnapshot, SourcesConfig,
    backend::checked_run,
    util,
    visibility::{Origin, Visibility, nonempty},
};

/// Cached pane reader, refreshed explicitly by the caller.
#[derive(Debug, Default)]
pub struct TmuxReader {
    snapshot: SourceSnapshot,
}
impl TmuxReader {
    /// Last snapshot's items.
    pub fn items(&self) -> &[FleetItem] {
        &self.snapshot.items
    }
    /// Refresh pane metadata, retaining previous items on command failure.
    pub fn refresh(
        &mut self,
        runner: &dyn CommandRunner,
        config: &SourcesConfig,
        now: u64,
    ) -> SourceSnapshot {
        let args = [
            "list-panes",
            "-a",
            "-F",
            "#{session_name}:#{window_index}.#{pane_index}|#{window_name}|#{pane_current_command}|#{pane_pid}|#{window_activity}|#{pane_current_path}",
        ];
        match checked_run(
            runner,
            &config.tmux_program,
            &args,
            config.command_timeout_secs,
        ) {
            Err(e) => {
                self.snapshot.failed(e, now);
                Visibility::new(config).retain(&mut self.snapshot.items);
            }
            Ok(bytes) => {
                let visibility = Visibility::new(config);
                let mut result = SourceSnapshot {
                    fetched_ms: now,
                    ..Default::default()
                };
                for raw in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
                    let Ok(s) = std::str::from_utf8(raw) else {
                        result.skipped += 1;
                        continue;
                    };
                    // The directory is last, so a `|` inside it cannot shift the other fields;
                    // five fields (no directory) are still accepted.
                    let fields: Vec<_> = s.splitn(6, '|').collect();
                    if !(5..=6).contains(&fields.len())
                        || fields[0].is_empty()
                        || fields[3].parse::<u32>().is_err()
                    {
                        result.skipped += 1;
                        continue;
                    }
                    let mut row = util::row(
                        format!("tmux:{}", fields[0]),
                        SourceKind::Tmux,
                        format!(
                            "{} {}",
                            fields[0]
                                .rsplit_once('.')
                                .map(|(w, _)| w)
                                .unwrap_or(fields[0]),
                            fields[1]
                        ),
                    );
                    row.detail = util::line(fields[2]);
                    if let Ok(seconds) = fields[4].trim().parse::<u64>() {
                        row.updated_ms = seconds.saturating_mul(1000);
                        row.state = if now.saturating_sub(row.updated_ms)
                            <= config.tmux_active_secs.saturating_mul(1000)
                        {
                            ItemState::Running
                        } else {
                            ItemState::Idle
                        };
                    }
                    row.open_hint = Some(format!(
                        "tmux switch-client -t {}",
                        util::shell_quote(fields[0])
                    ));
                    row.origin = Origin {
                        session: nonempty(fields[0].split_once(':').map_or(fields[0], |(s, _)| s)),
                        workspace: nonempty(fields[1]),
                        project: fields.get(5).and_then(|path| nonempty(path)),
                        ..Default::default()
                    };
                    // Private panes are dropped without counting, so counts reveal nothing.
                    if visibility.allows_item(&row) {
                        result.items.push(row);
                    }
                }
                self.snapshot = result;
            }
        }
        self.snapshot.clone()
    }
}
