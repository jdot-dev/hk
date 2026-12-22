//! Small shared pieces; screens supply content and never choose colours.
use crate::theme::{self, Theme};
use hsk_sources::{FleetItem, ItemState};
use ratatui::{
    Frame,
    layout::Rect,
    style::Modifier,
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(crate) fn line(frame: &mut Frame<'_>, area: Rect, row: u16, text: Line<'_>) {
    if row < area.height {
        frame.render_widget(
            Paragraph::new(text),
            Rect::new(area.x, area.y + row, area.width, 1),
        );
    }
}
pub(crate) fn inset(area: Rect) -> Rect {
    Rect::new(
        area.x + theme::PAD.min(area.width),
        area.y,
        area.width.saturating_sub(2 * theme::PAD),
        area.height,
    )
}
pub(crate) fn rule(frame: &mut Frame<'_>, area: Rect, row: u16, label: &str, t: &Theme) {
    let label = t.fit(label, area.width.saturating_sub(4) as usize);
    let rest = usize::from(area.width).saturating_sub(label.width() + 2);
    line(
        frame,
        area,
        row,
        Line::from(vec![
            Span::styled(label, t.dim()),
            Span::raw("  "),
            Span::styled(t.rule().repeat(rest), t.faint()),
        ]),
    );
}
/// Reserve space for the text at the cursor even when the search exceeds the pane.
pub(crate) fn search_rule(
    frame: &mut Frame<'_>,
    area: Rect,
    title: &str,
    query: &str,
    typing: bool,
    t: &Theme,
) {
    let width = usize::from(area.width.saturating_sub(2));
    let title = t.fit(
        title,
        if typing || !query.is_empty() {
            width / 2
        } else {
            width.saturating_sub(14)
        },
    );
    let cursor = if typing { "_" } else { "" };
    let room = width.saturating_sub(title.width() + 3 + cursor.len());
    let mut text = t.clean(query);
    if text.width() > room {
        let mut left = room.saturating_sub(1);
        let mut start = text.len();
        for (i, ch) in text.char_indices().rev() {
            let Some(rest) = left.checked_sub(ch.width().unwrap_or(0)) else {
                break;
            };
            left = rest;
            start = i;
        }
        text.replace_range(..start, t.ellipsis());
    }
    let search = if !typing && query.is_empty() {
        "/ Search".to_owned()
    } else {
        format!("/ {text}{cursor}")
    };
    let space = usize::from(area.width).saturating_sub(title.width() + 2);
    let search_width = space.min(36.max(search.width() + 2));
    let gap = usize::from(area.width).saturating_sub(title.width() + search_width);
    let color = if typing {
        t.accent()
    } else if query.is_empty() {
        t.dim()
    } else {
        t.text()
    };
    line(
        frame,
        area,
        0,
        Line::from(vec![
            Span::styled(title, t.text().add_modifier(Modifier::BOLD)),
            Span::raw(" ".repeat(gap)),
            Span::styled(
                format!(" {}", t.pad(&search, search_width.saturating_sub(1), false)),
                t.tint(color),
            ),
        ]),
    );
}
pub(crate) fn heading(
    frame: &mut Frame<'_>,
    area: Rect,
    row: u16,
    label: &str,
    count: usize,
    stale: Option<u64>,
    t: &Theme,
) {
    rule(
        frame,
        area,
        row,
        &format!(
            "{}  {count}{}",
            label.to_uppercase(),
            stale
                .map(|s| format!("  stale {}", theme::age(s)))
                .unwrap_or_default()
        ),
        t,
    );
}
pub(crate) fn empty(frame: &mut Frame<'_>, area: Rect, text: &str, t: &Theme) {
    frame.render_widget(
        Paragraph::new(t.clean(text))
            .style(t.dim().add_modifier(Modifier::ITALIC))
            .wrap(Wrap { trim: false }),
        area,
    );
}
pub(crate) fn facts(frame: &mut Frame<'_>, area: Rect, facts: &[(&str, String)], t: &Theme) {
    for (i, (key, value)) in facts.iter().enumerate().take(area.height as usize) {
        let gutter = 8.min(area.width as usize);
        line(
            frame,
            area,
            i as u16,
            Line::from(vec![
                Span::styled(t.pad(key, gutter, true), t.dim()),
                Span::raw("  "),
                Span::styled(
                    t.fit(value, area.width.saturating_sub(gutter as u16 + 2) as usize),
                    t.text(),
                ),
            ]),
        );
    }
}
pub(crate) fn pill(text: &str, style: ratatui::style::Style) -> Span<'static> {
    Span::styled(format!(" {text} "), style)
}
pub(crate) fn chip(text: &str, checked: bool, focused: bool, t: &Theme) -> Span<'static> {
    let mark = match (checked, t.ascii) {
        (false, _) => "[ ]",
        (true, true) => "[x]",
        (true, false) => "[✓]",
    };
    let style = if checked {
        t.state(ItemState::Running)
    } else {
        t.text()
    };
    Span::styled(
        format!(
            "{}{} {}",
            if focused { ">" } else { " " },
            mark,
            t.clean(text)
        ),
        if checked || focused {
            t.tint(style)
        } else {
            style
        },
    )
}
pub(crate) fn trace(times: &[u64], now: u64, t: &Theme) -> (String, bool) {
    let mut bins = [0u32; 8];
    for ts in times {
        if *ts <= now && now - *ts < 300_000 {
            let i = 7 - ((now - *ts) / 40_000).min(7) as usize;
            bins[i] = bins[i].saturating_add(1);
        }
    }
    let max = bins.iter().copied().max().unwrap_or(0);
    let chars = t.trace_steps();
    let chars: Vec<_> = chars.chars().collect();
    (
        bins.iter()
            .map(|n| {
                chars[if max == 0 {
                    0
                } else {
                    (*n as usize * (chars.len() - 1)).div_ceil(max as usize)
                }]
            })
            .collect(),
        max == 0,
    )
}
pub(crate) struct Strip<'a> {
    pub item: &'a FleetItem,
    pub selected: bool,
    pub stale: bool,
    pub times: &'a [u64],
    pub now: u64,
    pub elapsed: u64,
}
pub(crate) fn strip(frame: &mut Frame<'_>, area: Rect, s: Strip<'_>, t: &Theme) {
    if area.width < 12 || area.height == 0 {
        return;
    }
    let i = s.item;
    let quiet = matches!(
        i.state,
        ItemState::Idle | ItemState::Done | ItemState::Cancelled | ItemState::Unknown
    );
    let base = if s.selected {
        t.selected(s.elapsed)
    } else {
        t.text()
    };
    let base = if quiet {
        base.add_modifier(Modifier::DIM)
    } else {
        base
    };
    frame.render_widget(
        Paragraph::new(" ".repeat(area.width as usize)).style(base),
        Rect::new(area.x, area.y, area.width, 1),
    );
    let state = if s.stale { t.dim() } else { t.state(i.state) };
    let width = area.width as usize;
    let trace_width = if i.state == ItemState::Running { 9 } else { 0 };
    let available = width.saturating_sub(12 + trace_width);
    let attention = i.attention.is_some();
    let detail = i.attention.as_deref().unwrap_or(&i.detail);
    let accepted = i.state == ItemState::Done && i.detail.ends_with(" · accepted");
    let detail_width = if accepted && available >= 26 {
        10
    } else if attention {
        // Reasons retain at least 24 cells; the title yields first.
        detail.width().min(available.saturating_sub(1 + 16).max(24))
    } else if !detail.is_empty() && available >= 24 + 1 + detail.width().min(18) {
        detail.width().min(18)
    } else {
        0
    };
    let title_width = available.saturating_sub(detail_width + usize::from(detail_width > 0));
    let title_style = if s.stale { t.dim() } else { t.text() };
    let title_style = if s.selected {
        title_style.add_modifier(Modifier::BOLD)
    } else {
        title_style
    };
    let (trace, flat) = trace(s.times, s.now, t);
    let mut spans = vec![
        Span::styled(
            t.rail(s.selected),
            if s.selected { t.accent() } else { state },
        ),
        Span::styled(t.glyph(i.state, s.now), state),
        Span::raw(" "),
        Span::styled(theme::tag(i.source), t.dim()),
        Span::raw("  "),
        Span::styled(t.pad(&i.title, title_width, false), title_style),
    ];
    if trace_width > 0 {
        spans.push(Span::styled(
            format!(" {trace}"),
            if flat { t.faint() } else { state },
        ));
    }
    if accepted && detail_width >= 10 {
        spans.push(Span::raw(" "));
        spans.push(pill("accepted", t.state(ItemState::Done)));
    } else if detail_width > 0 {
        spans.push(Span::styled(
            format!(
                " {}",
                t.pad(
                    i.attention.as_deref().unwrap_or(&i.detail),
                    detail_width,
                    true
                )
            ),
            if i.attention.is_some() {
                state
            } else {
                t.dim()
            },
        ));
    }
    spans.push(Span::styled(
        format!(
            " {}",
            t.pad(
                &if i.updated_ms == 0 {
                    "?".into()
                } else {
                    theme::age(s.now.saturating_sub(i.updated_ms))
                },
                4,
                true
            )
        ),
        t.dim(),
    ));
    line(frame, area, 0, Line::from(spans).style(base));
    background(frame, area, base);
}
// Ratatui resets wide-glyph continuation cells; restore only the row background.
pub(crate) fn background(frame: &mut Frame<'_>, area: Rect, style: ratatui::style::Style) {
    if let Some(bg) = style.bg {
        for x in area.x..area.right() {
            frame.buffer_mut()[(x, area.y)].set_bg(bg);
        }
    }
}
pub(crate) fn modal_width(area: Rect) -> u16 {
    area.width.saturating_sub(6).min(84)
}
pub(crate) struct Modal {
    pub(crate) title: &'static str,
    pub(crate) lines: Vec<Line<'static>>,
    pub(crate) pinned: Vec<Line<'static>>,
}
impl Modal {
    pub(crate) fn page_size(&self, height: u16) -> usize {
        usize::from(height.saturating_sub(8))
            .saturating_sub(self.pinned.len())
            .max(1)
    }
    pub(crate) fn limit(&self, height: u16) -> usize {
        self.lines.len().saturating_sub(self.page_size(height))
    }
}
pub(crate) fn modal(frame: &mut Frame<'_>, panel: Modal, offset: usize, t: &Theme) -> Rect {
    let a = frame.area();
    let width = modal_width(a);
    let limit = panel.limit(a.height);
    let first = offset.min(limit);
    let end = (first + panel.page_size(a.height)).min(panel.lines.len());
    let height = (end - first + panel.pinned.len() + 4) as u16;
    let area = Rect::new(
        a.x + (a.width - width) / 2,
        a.y + (a.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, area);
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(if t.ascii {
            ratatui::widgets::BorderType::Plain
        } else {
            ratatui::widgets::BorderType::Rounded
        })
        .border_style(t.faint())
        .style(t.tint(t.text()))
        .title(Span::styled(
            format!(" {} ", t.clean(panel.title)),
            t.text().add_modifier(Modifier::BOLD),
        ));
    if limit > 0 {
        block = block.title_bottom(
            Line::styled(
                format!(" PgUp/Dn  {}-{end} of {} ", first + 1, panel.lines.len()),
                t.accent(),
            )
            .right_aligned(),
        );
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);
    // Plain ratatui borders are Unicode; replace all border glyphs for ASCII mode.
    if t.ascii {
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                if y == area.y || y + 1 == area.bottom() {
                    if !frame.buffer_mut()[(x, y)].symbol().is_ascii() {
                        frame.buffer_mut()[(x, y)].set_symbol("-");
                    }
                } else if x == area.x || x + 1 == area.right() {
                    frame.buffer_mut()[(x, y)].set_symbol("|");
                }
            }
        }
        for x in [area.x, area.right() - 1] {
            for y in [area.y, area.bottom() - 1] {
                frame.buffer_mut()[(x, y)].set_symbol("+");
            }
        }
    }
    let mut lines: Vec<_> = panel
        .lines
        .into_iter()
        .skip(first)
        .take(end - first)
        .collect();
    lines.extend(panel.pinned);
    frame.render_widget(
        Paragraph::new(lines),
        Rect::new(
            inner.x + 1,
            inner.y + 1,
            inner.width.saturating_sub(2),
            inner.height.saturating_sub(1),
        ),
    );
    area
}
pub(crate) fn toast(frame: &mut Frame<'_>, area: Rect, text: &str, error: bool, t: &Theme) {
    line(
        frame,
        area,
        0,
        Line::styled(
            t.fit(text, area.width as usize),
            if error {
                t.state(ItemState::Failed)
            } else {
                t.text()
            },
        ),
    );
}
/// The toast line in the "needs you" colour, for notices such as `served by fallback <id>`.
pub(crate) fn attention_toast(frame: &mut Frame<'_>, area: Rect, text: &str, t: &Theme) {
    line(
        frame,
        area,
        0,
        Line::styled(
            t.fit(text, area.width as usize),
            t.state(ItemState::NeedsYou),
        ),
    );
}

/// A second line keeps the reason, source and state separate from the title.
pub(crate) fn card(frame: &mut Frame<'_>, area: Rect, s: Strip<'_>, t: &Theme) {
    let i = s.item;
    let state = if s.stale { t.dim() } else { t.state(i.state) };
    let base = if s.selected {
        t.selected(s.elapsed)
    } else {
        t.panel()
    };
    let quiet = matches!(
        i.state,
        ItemState::Idle | ItemState::Done | ItemState::Cancelled | ItemState::Unknown
    );
    let base = if quiet {
        base.add_modifier(Modifier::DIM)
    } else {
        base
    };
    frame.buffer_mut().set_style(area, base);
    let rail = Span::styled(
        t.rail(s.selected),
        if s.selected { t.accent() } else { state },
    );
    let age = if i.updated_ms == 0 {
        "?".to_owned()
    } else {
        theme::age(s.now.saturating_sub(i.updated_ms))
    };
    let source = theme::source_name(i.source);
    let end = format!("  {source}  {} ", t.pad(&age, 4, true));
    let space = (area.width as usize).saturating_sub(4 + end.width());
    let title = if s.stale {
        t.dim()
    } else {
        t.text().add_modifier(Modifier::BOLD)
    };
    line(
        frame,
        area,
        0,
        Line::from(vec![
            rail.clone(),
            Span::styled(format!(" {} ", t.glyph(i.state, s.now)), state),
            Span::styled(t.pad(&i.title, space, false), title),
            Span::styled(end, t.dim()),
        ]),
    );
    let status = if s.stale {
        "stale"
    } else {
        theme::state_name(i.state)
    };
    let reason = i.attention.as_deref().unwrap_or(&i.detail);
    let show_trace = i.state == ItemState::Running && area.width >= 50;
    let space =
        (area.width as usize).saturating_sub(status.width() + 6 + if show_trace { 10 } else { 0 });
    let mut parts = vec![
        rail,
        Span::styled(format!("   {status}  "), state),
        Span::styled(
            t.pad(reason, space, false),
            if i.attention.is_some() {
                state
            } else {
                t.dim()
            },
        ),
    ];
    if show_trace {
        let (trace, flat) = trace(s.times, s.now, t);
        parts.push(Span::styled(
            format!(" {trace} "),
            if flat { t.faint() } else { state },
        ));
    }
    line(frame, area, 1, Line::from(parts));
    for y in area.y..area.bottom() {
        background(frame, Rect::new(area.x, y, area.width, 1), base);
    }
}
