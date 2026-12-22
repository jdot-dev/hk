//! A read-only project view. The caller supplies sanitized rows and owns the journal.
use crate::{
    Config, Error,
    terminal::{Guard, PanicSignal},
    theme::Theme,
    widgets::{background, inset, line, pill, rule},
};
use crossterm::event::{
    Event, EventStream, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use futures_util::StreamExt;
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    style::Modifier,
    text::{Line, Span},
};
use std::{io, time::Duration};
use tokio_util::sync::CancellationToken;

/// One selectable provider or task. No prompts or answers are included.
pub struct Row {
    /// Short display name.
    pub name: String,
    /// Textual state, also present without colour.
    pub status: String,
    /// Remaining request allowance as a percent, when known.
    pub remaining: Option<u8>,
    /// Extra fact for wider terminals.
    pub summary: String,
    /// Information to display in the inspector.
    pub details: Vec<String>,
    /// Highlight and include in the review filter.
    pub attention: bool,
}

/// One snapshot of a project and its admission limits.
pub struct Board {
    /// Lifecycle label.
    pub phase: String,
    /// Verified zero-price responses, no cloud requests or incomplete billing evidence.
    pub spend: String,
    /// Summary counters.
    pub counts: String,
    /// Job completion percentage.
    pub progress: u8,
    /// Next useful action for the parent.
    pub hint: String,
    /// Ordered provider rows.
    pub providers: Vec<Row>,
    /// Tasks in plan order.
    pub tasks: Vec<Row>,
}

#[derive(Default)]
struct Cursor {
    tab: usize,
    selected: usize,
    start: usize,
    visible: usize,
    len: usize,
    stride: usize,
    shortcuts: Vec<(u16, usize, usize)>,
    finding: bool,
    query: String,
}

impl Cursor {
    fn select(&mut self, tab: usize) {
        self.tab = tab;
        self.selected = 0;
        self.finding = false;
        self.query.clear();
    }
    fn move_by(&mut self, n: isize) {
        self.selected = self
            .selected
            .saturating_add_signed(n)
            .min(self.len.saturating_sub(1));
    }
    fn input(&mut self, event: Event) -> bool {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release && self.finding => {
                match key.code {
                    KeyCode::Esc => {
                        self.query.clear();
                        self.finding = false;
                    }
                    KeyCode::Enter => {
                        self.finding = false;
                        return true;
                    }
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        return false;
                    }
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        self.query.clear()
                    }
                    KeyCode::Backspace => {
                        self.query.pop();
                    }
                    KeyCode::Char(ch) if !ch.is_control() && self.query.len() < 128 => {
                        self.query.push(ch)
                    }
                    _ => return true,
                }
                self.selected = 0;
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => match key.code {
                KeyCode::Char('/') => self.finding = true,
                KeyCode::Esc if !self.query.is_empty() => {
                    self.query.clear();
                    self.selected = 0;
                }
                KeyCode::Esc | KeyCode::Char('q') => return false,
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return false;
                }
                KeyCode::Tab | KeyCode::Right => self.select((self.tab + 1) % 3),
                KeyCode::BackTab | KeyCode::Left => self.select((self.tab + 2) % 3),
                KeyCode::Char(c @ '1'..='3') => self.select(c as usize - '1' as usize),
                KeyCode::Down | KeyCode::Char('j') => self.move_by(1),
                KeyCode::Up | KeyCode::Char('k') => self.move_by(-1),
                KeyCode::Home => self.selected = 0,
                KeyCode::End => self.selected = self.len.saturating_sub(1),
                KeyCode::PageDown => self.move_by(self.visible as isize),
                KeyCode::PageUp => self.move_by(-(self.visible as isize)),
                _ => {}
            },
            Event::Mouse(m) => match m.kind {
                MouseEventKind::ScrollDown => self.move_by(1),
                MouseEventKind::ScrollUp => self.move_by(-1),
                MouseEventKind::Down(MouseButton::Left)
                    if m.row == 4 && (1..46).contains(&m.column) =>
                {
                    self.select(usize::from(m.column - 1) / 15)
                }
                MouseEventKind::Down(MouseButton::Left) if m.row == 3 => self.finding = true,
                MouseEventKind::Down(MouseButton::Left) if m.row >= 6 => {
                    if let Some(&(_, tab, i)) = self.shortcuts.iter().find(|(y, _, _)| *y == m.row)
                    {
                        self.select(tab);
                        self.selected = i;
                    } else {
                        let offset = usize::from(m.row - 6) / self.stride.max(1);
                        let i = self.start + offset;
                        if offset < self.visible && i < self.len {
                            self.selected = i;
                        }
                    }
                }
                _ => {}
            },
            _ => {}
        }
        true
    }
}

fn bar(t: &Theme, percent: u8, width: usize) -> Vec<Span<'static>> {
    let n = (usize::from(percent.min(100)) * width + 50) / 100;
    vec![
        Span::styled(t.progress_fill().repeat(n), t.style(&t.palette.free)),
        Span::styled(t.rule().repeat(width - n), t.faint()),
    ]
}

/// Use spare space on the provider page for direct links to actionable tasks.
fn highlights(f: &mut Frame<'_>, board: &Board, c: &mut Cursor, t: &Theme, mut y: u16, end: u16) {
    let area = inset(f.area());
    let width = usize::from(area.width);
    for (label, state) in [
        ("3 Review", ""),
        ("Active workers", "running"),
        ("Next tasks", "queued"),
        ("Waiting on dependencies", "blocked"),
        ("Completed", "done"),
    ] {
        if y + 2 > end {
            break;
        }
        let mut section = false;
        let mut count = 0;
        for (i, row) in board.tasks.iter().enumerate() {
            if !(state.is_empty() && row.attention || !row.attention && row.status == state) {
                continue;
            }
            if !section {
                rule(f, area, y, label, t);
                y += 1;
                section = true;
            }
            let (tab, index) = if state.is_empty() { (2, count) } else { (1, i) };
            c.shortcuts.push((y, tab, index));
            let name = (width / 3).min(35);
            line(
                f,
                area,
                y,
                Line::from(vec![
                    Span::styled(if row.attention { "! " } else { "  " }, t.accent()),
                    Span::styled(t.pad(&row.name, name, false), t.text()),
                    Span::styled(
                        t.pad(&row.status, 17, false),
                        if row.attention {
                            t.style(&t.palette.needs_you)
                        } else {
                            t.dim()
                        },
                    ),
                    Span::styled(t.fit(&row.summary, width - name - 19), t.dim()),
                ]),
            );
            y += 1;
            count += 1;
            if y >= end || count >= 6 {
                break;
            }
        }
    }
}

fn paint(f: &mut Frame<'_>, board: &Board, c: &mut Cursor, t: &Theme) {
    let full = f.area();
    background(f, full, t.page());
    let area = inset(full);
    c.shortcuts.clear();
    if full.width < 60 || full.height < 16 {
        c.visible = 0;
        line(
            f,
            area,
            0,
            Line::styled("Free Swarm needs 60 x 16. Press q to close.", t.accent()),
        );
        return;
    }
    let w = usize::from(area.width);
    let h = area.height;
    line(
        f,
        area,
        0,
        Line::from(vec![
            pill("HK", t.primary()),
            Span::styled("  Free Swarm    ", t.accent().add_modifier(Modifier::BOLD)),
            Span::styled(t.pad(&board.phase, w - 36, false), t.text()),
            Span::styled("$0 spend limit", t.style(&t.palette.free)),
        ]),
    );
    line(f, area, 1, Line::styled(t.fit(&board.counts, w), t.text()));
    let mut meter = bar(t, board.progress, w - 7);
    meter.push(Span::styled(format!("  {:>3}%", board.progress), t.dim()));
    line(f, area, 2, Line::from(meter));
    let query = c.query.to_lowercase();
    let rows: Vec<_> = if c.tab == 0 {
        &board.providers
    } else {
        &board.tasks
    }
    .iter()
    .filter(|r| c.tab != 2 || r.attention)
    .filter(|r| {
        query.is_empty()
            || [&r.name, &r.status, &r.summary]
                .iter()
                .any(|s| s.to_lowercase().contains(&query))
    })
    .collect();
    let find = if c.finding {
        format!("Find   {}_", c.query)
    } else if query.is_empty() {
        "/ Find by name, state or route".into()
    } else {
        format!("Filter   {}   Esc clear", c.query)
    };
    let cost = if c.finding { 0 } else { 20 };
    line(
        f,
        area,
        3,
        Line::from(vec![
            Span::styled(
                t.pad(&find, w - cost, false),
                if c.finding {
                    t.tint(t.accent())
                } else {
                    t.dim()
                },
            ),
            Span::styled(
                t.pad(&board.spend, cost, true),
                if board.spend.ends_with("unknown") {
                    t.style(&t.palette.needs_you)
                } else {
                    t.text()
                },
            ),
        ]),
    );
    c.len = rows.len();
    c.selected = c.selected.min(c.len.saturating_sub(1));
    let mut tabs = vec![];
    for (i, name) in ["1 Providers", "2 Tasks", "3 Review"]
        .into_iter()
        .enumerate()
    {
        tabs.push(Span::styled(
            format!(" {name:<14}"),
            if c.tab == i { t.primary() } else { t.panel() },
        ));
    }
    tabs.push(Span::styled(
        t.pad(
            &format!("{}/{}", (c.selected + 1).min(c.len), c.len),
            w - 45,
            true,
        ),
        t.dim(),
    ));
    line(f, area, 4, Line::from(tabs));
    let foot = h - 2;
    let inspect = if h >= 21 { 5 } else { 3 };
    let bottom = foot - inspect;
    let space = usize::from(bottom - 6);
    c.stride = if c.tab == 0 && rows.len() <= space / 2 {
        2
    } else {
        1
    };
    c.visible = space / c.stride;
    c.start = c
        .selected
        .saturating_sub(c.visible / 2)
        .min(c.len.saturating_sub(c.visible));
    let label = if c.tab == 0 {
        "Project allowances  /  requests left"
    } else {
        "Task  /  status  /  route"
    };
    rule(f, area, 5, label, t);
    if rows.is_empty() {
        line(
            f,
            area,
            6,
            Line::styled(
                if query.is_empty() {
                    "No tasks need individual review."
                } else {
                    "No matches. Press Esc to clear the filter."
                },
                t.dim(),
            ),
        );
    }
    for (i, r) in rows.iter().enumerate().skip(c.start).take(c.visible) {
        let selected = c.selected == i;
        let name = (w / 4).clamp(14, 35);
        let mut spans = vec![
            Span::styled(if selected { "> " } else { "  " }, t.accent()),
            Span::styled(t.pad(&r.name, name, false), t.text()),
            Span::raw("  "),
            Span::styled(
                t.pad(&r.status, 15, false),
                if r.attention {
                    t.style(&t.palette.needs_you)
                } else {
                    t.style(&t.palette.running)
                },
            ),
        ];
        let mut left = w - name - 19;
        if let Some(n) = r.remaining {
            let width = left.saturating_sub(22).clamp(3, 16);
            spans.extend(bar(t, n, width));
            spans.push(Span::styled(format!(" {n:>3}% "), t.dim()));
            left -= width + 6;
        }
        spans.push(Span::styled(t.fit(&r.summary, left), t.dim()));
        let y = 6 + ((i - c.start) * c.stride) as u16;
        let style = if selected { t.selected(150) } else { t.page() };
        line(f, area, y, Line::from(spans).style(style));
        if c.stride == 2
            && let Some(usage) = r.details.get(1)
        {
            let detail = r.details.first().map_or("", String::as_str);
            let right = usage.len().min(w - 5);
            line(
                f,
                area,
                y + 1,
                Line::from(vec![
                    Span::raw("  "),
                    Span::styled(t.pad(detail, w - right - 4, false), t.dim()),
                    Span::raw("  "),
                    Span::styled(t.fit(usage, right), t.dim()),
                ])
                .style(style),
            );
        }
    }
    let extra = 6 + (rows.len().min(c.visible) * c.stride) as u16;
    if c.tab == 0 && !rows.is_empty() && query.is_empty() && extra + 2 <= bottom {
        highlights(f, board, c, t, extra, bottom);
    }
    if let Some(row) = rows.get(c.selected) {
        rule(f, area, bottom, &row.name, t);
        for (j, detail) in row.details.iter().take((inspect - 1) as usize).enumerate() {
            line(
                f,
                area,
                bottom + 1 + j as u16,
                Line::styled(t.fit(detail, w), t.text()),
            );
        }
    }
    line(
        f,
        area,
        foot,
        Line::styled(t.fit(&board.hint, w), t.accent()),
    );
    line(
        f,
        area,
        foot + 1,
        Line::styled(
            if c.finding {
                "Type to filter   Enter apply   Ctrl-U clear   Esc cancel"
            } else {
                "Tab views   Up/Down select   PgUp/PgDn scroll   q close"
            },
            t.dim(),
        ),
    );
}

/// Render the same project view in a pipe or a test without entering raw mode.
pub fn frame(board: &Board, config: &Config, size: (u16, u16)) -> Result<String, Error> {
    use unicode_width::UnicodeWidthStr;
    let (w, h) = size;
    if !(1..=500).contains(&w) || !(1..=200).contains(&h) {
        return Err(Error::Invalid("use a frame up to 500x200".into()));
    }
    let t = Theme::new(config);
    let term = crate::snapshot::draw(w, h, |f| paint(f, board, &mut Cursor::default(), &t));
    let buffer = term.backend().buffer();
    let mut out = Vec::new();
    for y in 0..h {
        let mut s = String::new();
        let mut x = 0;
        while x < w {
            let value = buffer[(x, y)].symbol();
            s.push_str(value);
            x += value.width().max(1) as u16;
        }
        out.push(s.trim_end().to_owned());
    }
    Ok(out.join("\n"))
}

/// Follow an on-disk project without holding the writer lock or contacting a provider.
pub async fn watch(
    config: &Config,
    cancel: CancellationToken,
    mut load: impl FnMut() -> Result<Board, Error>,
) -> Result<(), Error> {
    let t = Theme::new(config);
    let mut board = load()?;
    let mut cursor = Cursor::default();
    let signal = PanicSignal {
        cancel: cancel.clone(),
        ..Default::default()
    };
    let _guard = Guard::enter(signal.clone())?;
    let mut term = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let mut events = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(750));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.tick().await;
    loop {
        signal.draw(|| term.draw(|f| paint(f, &board, &mut cursor, &t)).map(|_| ()))?;
        tokio::select! {
            _=cancel.cancelled()=>break,
            _=tick.tick()=>board=load()?,
            item=events.next()=>{
                let Some(ev)=item else {break};
                if !cursor.input(ev?) {break;}
            }
        }
    }
    signal.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;
    use unicode_width::UnicodeWidthStr;
    fn fixture() -> Board {
        let row = |name: String, attention| Row {
            name,
            status: if attention { "unchecked" } else { "local" }.into(),
            summary: "0/250  in 23h59m".into(),
            remaining: Some(0),
            attention,
            details: vec!["fixture".into(), "2 calls".into()],
        };
        Board {
            phase: "waiting".into(),
            counts: "499/500 done".into(),
            spend: "Cloud cost unknown".into(),
            progress: 99,
            hint: "Return for review".into(),
            providers: vec![
                row("Basalt".into(), false),
                row("Router".into(), true),
                row("Zen".into(), false),
            ],
            tasks: (0..500)
                .map(|i| row(format!("job-{i:03}"), i == 499))
                .collect(),
        }
    }
    #[test]
    fn compact_wide_and_small_terminals_are_bounded_and_preserve_quota_evidence() {
        let board = fixture();
        let config = Config {
            glyphs: "ascii".into(),
            ..Default::default()
        };
        for (w, h) in [(60, 16), (80, 24), (120, 36)] {
            let screen = frame(&board, &config, (w, h)).unwrap();
            assert_eq!(screen.lines().count(), usize::from(h));
            assert!(screen.lines().all(|s| s.width() <= usize::from(w)));
            for part in [
                "0/250",
                "499/500",
                "99%",
                "Cloud cost unknown",
                "job-499",
                "q close",
            ] {
                assert!(screen.contains(part), "{part} missing\n{screen}");
            }
        }
        assert!(
            frame(&board, &config, (48, 12))
                .unwrap()
                .contains("60 x 16")
        );
        assert!(frame(&board, &config, (65535, 65535)).is_err());
    }
    #[test]
    fn filter_input_and_navigation_survive_live_size_changes() {
        let mut c = Cursor {
            len: 500,
            visible: 8,
            ..Default::default()
        };
        let key = |k| Event::Key(KeyEvent::new(k, KeyModifiers::NONE));
        c.input(key(KeyCode::End));
        assert_eq!(c.selected, 499);
        c.input(key(KeyCode::PageUp));
        assert_eq!(c.selected, 491);
        c.input(key(KeyCode::Char('/')));
        for ch in "queued".chars() {
            assert!(c.input(key(KeyCode::Char(ch))));
        }
        c.input(key(KeyCode::Enter));
        assert_eq!(c.query, "queued");
        assert_eq!(c.selected, 0);
        assert!(c.input(key(KeyCode::Esc)));
        assert!(c.query.is_empty());
        assert!(!c.input(key(KeyCode::Esc)));
    }
}
