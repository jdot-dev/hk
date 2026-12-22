//! Run history, drawn only from the public snapshot already in memory.
use crate::{
    app::{App, RunCounts, RunRow, Source},
    theme::{self, Theme},
    widgets as w,
};
use hsk_sources::ItemState;
use ratatui::{
    Frame,
    layout::Rect,
    style::Modifier,
    text::{Line, Span},
};

impl RunRow {
    // Supervisor IDs are timestamps plus PIDs. Preserve the full ID in the inspector.
    pub(crate) fn label(&self) -> &str {
        if self.title.get(10..11) == Some("T") && self.title.contains("Z-") {
            self.dir
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&self.title)
        } else {
            &self.title
        }
    }
    pub(crate) fn live(&self) -> bool {
        self.state == ItemState::Running && !self.counts.finished
    }

    pub(crate) fn status(&self) -> (ItemState, &'static str) {
        let c = &self.counts;
        if !c.finished {
            return (self.state, theme::state_name(self.state));
        }
        // A ledger's aggregate failure flag can include hidden siblings.
        if c.failed > 0 || c.timed_out > 0 || c.budget_exceeded > 0 || c.max_turns > 0 {
            (ItemState::Failed, "failed")
        } else if c.not_accepted > 0 || c.inconclusive > 0 {
            (ItemState::NeedsYou, "review")
        } else if c.cancelled > 0 {
            (ItemState::Cancelled, "cancelled")
        } else if c.completed < c.tasks {
            (ItemState::Unknown, "partial")
        } else {
            (ItemState::Done, "done")
        }
    }
}

/// Keep the selected row, the table heading and the outcome summary on screen together.
pub(crate) fn capacity(body: u16) -> usize {
    usize::from(body.saturating_sub(if body >= 16 { 10 } else { 6 }).max(1))
}

fn elapsed(ms: u64) -> String {
    match ms {
        0 => "-".into(),
        1..1000 => format!("{ms}ms"),
        1000..60_000 => format!("{}s", ms / 1000),
        60_000..3_600_000 => format!("{}m {:02}s", ms / 60_000, (ms / 1000) % 60),
        3_600_000..86_400_000 => format!("{}h {:02}m", ms / 3_600_000, (ms / 60_000) % 60),
        _ => theme::age(ms),
    }
}

struct Columns {
    title: usize,
    meter: usize,
    started: usize,
    outcome: usize,
}

impl Columns {
    fn new(width: u16) -> Self {
        let meter = if width >= 96 {
            12
        } else if width >= 74 {
            8
        } else {
            6
        };
        let started = if width >= 88 {
            18
        } else if width >= 74 {
            13
        } else {
            0
        };
        let outcome = if width >= 106 { 17 } else { 0 };
        // Rail 2, state 13, progress 2 + meter + 1 + 9, elapsed 10.
        let title = usize::from(width).saturating_sub(37 + meter + started + outcome);
        Self {
            title,
            meter,
            started,
            outcome,
        }
    }

    fn heading(&self, t: &Theme) -> String {
        format!(
            "  {}  {}  {}{}{}  {}",
            t.pad("RUN", self.title, false),
            t.pad("STATE", 11, false),
            t.pad("PROGRESS", self.meter + 10, false),
            t.pad("  OUTCOME", self.outcome, false),
            t.pad("  STARTED", self.started, false),
            t.pad("ELAPSED", 8, true)
        )
    }

    fn row(&self, app: &App, run: &RunRow, selected: bool) -> Line<'static> {
        let t = &app.theme;
        let c = &run.counts;
        let (state, label) = run.status();
        let base = if selected {
            t.selected(app.now.saturating_sub(app.selection_at))
        } else {
            t.text()
        };
        let fill = if c.tasks == 0 {
            0
        } else {
            (u64::from(c.completed.min(c.tasks)) * self.meter as u64 / u64::from(c.tasks)) as usize
        };
        let mut spans = vec![
            Span::styled(
                format!("{} ", t.rail(selected)),
                if selected { t.accent() } else { t.state(state) },
            ),
            Span::styled(
                t.pad(run.label(), self.title, false),
                if selected {
                    base.add_modifier(Modifier::BOLD)
                } else {
                    base
                },
            ),
            Span::styled(
                format!("  {} {}  ", t.glyph(state, app.now), t.pad(label, 9, false)),
                t.state(state),
            ),
            Span::styled(t.progress_fill().repeat(fill), t.state(state)),
            Span::styled(t.rule().repeat(self.meter - fill), t.faint()),
            Span::styled(
                format!(
                    " {}",
                    t.pad(&format!("{}/{}", c.completed, c.tasks), 9, false)
                ),
                t.text(),
            ),
        ];
        if self.outcome > 0 {
            let (text, state) = outcome(c);
            spans.push(Span::styled(
                format!("  {}", t.pad(&text, self.outcome - 2, false)),
                t.state(state),
            ));
        }
        if self.started > 0 {
            let stamp = run.started.replace('T', " ");
            let start = if self.started == 13 { 5 } else { 0 };
            let text = stamp.get(start..16).unwrap_or(&stamp);
            spans.push(Span::styled(
                format!("  {}", t.pad(text, self.started - 2, false)),
                t.dim(),
            ));
        }
        spans.push(Span::styled(
            format!("  {}", t.pad(&elapsed(c.wall_ms), 8, true)),
            t.dim(),
        ));
        Line::from(spans).style(base)
    }
}

fn outcome(c: &RunCounts) -> (String, ItemState) {
    for (value, label, state) in [
        (c.failed, "failed", ItemState::Failed),
        (c.timed_out, "timed out", ItemState::Failed),
        (c.budget_exceeded, "over budget", ItemState::Failed),
        (c.max_turns, "turn limit", ItemState::Failed),
        (c.not_accepted, "rejected", ItemState::NeedsYou),
        (c.inconclusive, "uncertain", ItemState::NeedsYou),
        (c.blocked, "blocked", ItemState::Blocked),
        (c.cancelled, "cancelled", ItemState::Cancelled),
        (c.accepted, "accepted", ItemState::Done),
        (c.done, "done", ItemState::Done),
    ] {
        if value > 0 {
            return (format!("{value} {label}"), state);
        }
    }
    ("-".into(), ItemState::Idle)
}

pub(crate) fn draw(frame: &mut Frame<'_>, area: Rect, app: &App, map: &mut crate::pointer::Map) {
    use crate::pointer::Action;
    map.add(
        crate::controls::row(area, 0),
        Action::key(crossterm::event::KeyCode::Char('/')),
    );
    let t = &app.theme;
    let count = app.run_indices.len();
    let title = if app.filtering || !app.run_query.is_empty() {
        format!("Runs  {count}/{}", app.runs.len())
    } else if count > capacity(area.height) {
        format!("Runs  {count}  [{} of {count}]", app.run_selected + 1)
    } else {
        format!("Runs  {count}")
    };
    w::search_rule(frame, area, &title, &app.run_query, app.filtering, t);
    if count == 0 {
        let hint = if !app.run_query.is_empty() {
            "No matching runs.  Esc clears the search"
        } else if app
            .freshness
            .get(&Source::Runs)
            .is_some_and(|f| f.error.is_some())
        {
            "Runs unavailable.  s source status   F5 retry"
        } else {
            "No recorded runs.  2 compose a task"
        };
        w::empty(frame, Rect::new(area.x, area.y + 2, area.width, 2), hint, t);
        return;
    }
    let cols = Columns::new(area.width);
    w::line(frame, area, 2, Line::styled(cols.heading(t), t.dim()));
    let mut y = 3;
    for index in (app.run_scroll..count).take(capacity(area.height)) {
        let Some(run) = app.run_at(index) else {
            continue;
        };
        let selected = index == app.run_selected;
        let line = cols.row(app, run, selected);
        let row = Rect::new(area.x, area.y + y, area.width, 1);
        map.add(row, Action::Row(index, run.key.clone()));
        let style = line.style;
        w::line(frame, row, 0, line);
        w::background(frame, row, style);
        y += 1;
    }
    if let Some(run) = app.run_at(app.run_selected) {
        if area.height.saturating_sub(y) > 3 {
            y += 1;
        }
        details(frame, area, y, app, run);
    }
}

fn details(frame: &mut Frame<'_>, area: Rect, y: u16, app: &App, run: &RunRow) {
    let t = &app.theme;
    let c = &run.counts;
    let label = if run.label() == run.title {
        run.title.clone()
    } else {
        format!("{} / {}", run.label(), run.title)
    };
    w::rule(frame, area, y, &label, t);
    let noun = if c.tasks == 1 { "task" } else { "tasks" };
    let mut stats = vec![Span::styled(format!("{} {noun}", c.tasks), t.text())];
    for (count, label, state) in [
        (c.running, "running", ItemState::Running),
        (c.blocked as usize, "blocked", ItemState::Blocked),
        (c.failed as usize, "failed", ItemState::Failed),
        (c.timed_out as usize, "timed out", ItemState::Failed),
        (c.budget_exceeded as usize, "over budget", ItemState::Failed),
        (c.max_turns as usize, "turn limit", ItemState::Failed),
        (c.cancelled as usize, "cancelled", ItemState::Cancelled),
        (c.done as usize, "done", ItemState::Done),
    ] {
        if count > 0 {
            stats.push(Span::styled(format!("   {count} {label}"), t.state(state)));
        }
    }
    let stats = Line::from(stats);
    let started = format!("Started {}", t.fit(&run.started, 32));
    let has_checks = c.accepted > 0 || c.not_accepted > 0 || c.inconclusive > 0;
    let mut checks = vec![];
    if has_checks {
        for (count, label, state) in [
            (c.not_accepted, "rejected", ItemState::NeedsYou),
            (c.inconclusive, "inconclusive", ItemState::NeedsYou),
            (c.accepted, "accepted", ItemState::Done),
        ] {
            if count > 0 {
                checks.push(Span::styled(format!("   {count} {label}"), t.state(state)));
            }
        }
    }
    let width = area.width as usize;
    let check_space = checks.iter().map(Span::width).sum::<usize>().max(12);
    let cards = area.height >= y + 6 && stats.width() + check_space + 9 <= width;
    let stamp_y = if cards {
        let left = (width * 3 / 5)
            .max(stats.width() + 4)
            .min(width - check_space - 5) as u16;
        let tasks = Rect::new(area.x, area.y + y + 1, left, 3);
        let verdict = Rect::new(tasks.right() + 1, tasks.y, area.width - left - 1, 3);
        crate::controls::panel(frame, tasks, "Task progress", "", false, t);
        crate::controls::panel(frame, verdict, "Checks", "", false, t);
        w::line(frame, crate::controls::inside(tasks), 0, stats);
        let summary = if has_checks {
            Line::from(checks)
        } else {
            Line::styled("No results", t.dim())
        };
        w::line(frame, crate::controls::inside(verdict), 0, summary);
        y + 4
    } else {
        w::line(frame, area, y + 1, stats);
        if has_checks {
            checks.insert(0, Span::styled("Checks", t.dim()));
            w::line(frame, area, y + 2, Line::from(checks));
        }
        y + 2 + u16::from(has_checks)
    };
    w::line(frame, area, stamp_y, Line::styled(started, t.dim()));
    let task_y = stamp_y + 2;
    let limit = area.height.saturating_sub(task_y) as usize;
    if limit == 0 {
        return;
    }
    let mut tasks: Vec<_> = app
        .fleet
        .get(&Source::Runs)
        .into_iter()
        .flatten()
        .filter(|item| item.parent.as_ref() == Some(&run.key))
        .collect();
    tasks.sort_by_key(|item| crate::needs::group_rank(app.group_name(item)));
    for (index, item) in tasks.into_iter().take(limit).enumerate() {
        let task_area = Rect::new(area.x, area.y + task_y + index as u16, area.width, 1);
        w::strip(
            frame,
            task_area,
            w::Strip {
                item,
                selected: false,
                stale: app.stale(Source::Runs),
                times: app.activity.get(&item.key).map_or(&[], Vec::as_slice),
                now: app.now,
                elapsed: 0,
            },
            t,
        );
    }
}
