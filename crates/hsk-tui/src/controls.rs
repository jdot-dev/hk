//! Shared one-row actions and labelled panels. Register only the area painted.
use crate::{
    pointer::{Action, Map},
    theme::Theme,
    widgets as w,
};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

pub(crate) fn row(area: Rect, index: u16) -> Rect {
    Rect::new(
        area.x,
        area.y + index.min(area.height),
        area.width,
        u16::from(index < area.height),
    )
}

pub(crate) fn button(
    frame: &mut Frame<'_>,
    map: &mut Map,
    area: Rect,
    label: &str,
    action: Action,
    style: Style,
) -> u16 {
    let width = label.width() as u16 + 2;
    if width > area.width || area.height == 0 {
        return 0;
    }
    let rect = Rect::new(area.x, area.y, width, 1);
    let text = if style.bg.is_none() {
        format!("[{label}]")
    } else {
        format!(" {label} ")
    };
    w::line(frame, rect, 0, Line::styled(text, style));
    map.add(rect, action);
    width
}

pub(crate) fn inside(area: Rect) -> Rect {
    let pad = u16::from(area.height >= 3);
    Rect::new(
        area.x + pad + 1,
        area.y + pad,
        area.width.saturating_sub((pad + 1) * 2),
        area.height.saturating_sub(pad * 2),
    )
}

/// A focus ring, accessible title and a short right-aligned hint.
pub(crate) fn panel(
    frame: &mut Frame<'_>,
    area: Rect,
    title: &str,
    hint: &str,
    focused: bool,
    t: &Theme,
) {
    if area.height < 3 || area.width < 6 {
        return;
    }
    frame
        .buffer_mut()
        .set_style(area, if focused { t.tint(t.text()) } else { t.panel() });
    let edge = if focused { t.accent() } else { t.faint() };
    let label = if focused { t.accent() } else { t.text() }.add_modifier(Modifier::BOLD);
    let [tl, tr, bl, br] = t.corners();
    let width = area.width as usize - 2;
    let title = format!(" {} ", t.fit(title, width.saturating_sub(2)));
    let free = width.saturating_sub(title.width());
    let hint = if hint.is_empty() || hint.width() + 3 > free {
        String::new()
    } else {
        format!(" {hint} ")
    };
    w::line(
        frame,
        area,
        0,
        Line::from(vec![
            Span::styled(tl, edge),
            Span::styled(title, label),
            Span::styled(t.rule().repeat(free - hint.width()), edge),
            Span::styled(hint, if focused { t.accent() } else { t.dim() }),
            Span::styled(tr, edge),
        ]),
    );
    for y in area.y + 1..area.bottom() - 1 {
        for x in [area.x, area.right() - 1] {
            frame.buffer_mut()[(x, y)]
                .set_symbol(t.vertical())
                .set_style(edge);
        }
    }
    w::line(
        frame,
        area,
        area.height - 1,
        Line::styled(format!("{bl}{}{br}", t.rule().repeat(width)), edge),
    );
}

use crate::app::{App, Screen};
use crossterm::event::KeyCode;

/// Pointer activation reuses the same key handlers, including live-ID checks.
pub(crate) fn hint(app: &App, key: &str) -> Option<Action> {
    use KeyCode::*;
    let code = match key {
        "Enter" => Enter,
        "Tab" => Tab,
        "Esc" => Esc,
        "Space" => Char(' '),
        "Del" => Delete,
        "F2" => F(2),
        "F5" => F(5),
        "F6" => F(6),
        "^R" => return Some(Action::ctrl('r')),
        "^A" => return Some(Action::ctrl('a')),
        "^U" => return Some(Action::ctrl('u')),
        "?" | "s" | "/" | "1" | "2" | "4" | "a" | "z" | "A" | "u" | "c" | "p" => {
            Char(key.chars().next()?)
        }
        _ => return None,
    };
    if !app.filtering
        && app.screen != Screen::Compose
        && matches!(code, Enter | Char(' ' | 'a' | 'z' | 'c' | 'p'))
    {
        return app.selected_id().map(|id| Action::Selected(code, id));
    }
    Some(Action::key(code))
}

pub(crate) fn toolbar(frame: &mut Frame<'_>, area: Rect, app: &App, map: &mut Map) {
    let t = &app.theme;
    let mut left = area;
    let mut add = |label: &str, key: &str, primary: bool| {
        if let Some(action) = hint(app, key) {
            let style = if primary {
                t.primary()
            } else {
                t.tint(t.text())
            };
            let width = button(frame, map, left, label, action, style);
            if width > 0 {
                left.width = left.width.saturating_sub(width + 1);
                left.x += width + 1;
            }
        }
    };
    if app.filtering {
        add("Enter apply", "Enter", true);
        add("Esc clear", "Esc", false);
        return;
    }
    match app.screen {
        Screen::Runs => {
            if !app.run_indices.is_empty() {
                add("Enter tasks", "Enter", true);
            }
            if app.run_at(app.run_selected).is_some_and(|r| r.live()) {
                add("c Cancel", "c", false);
            }
            if !app.run_query.is_empty() {
                add("Esc clear", "Esc", false);
            } else {
                add("+ Compose", "2", app.run_indices.is_empty());
            }
            add("F5 refresh", "F5", false);
        }
        Screen::NeedsYou => {
            let selected = app.selected_id();
            if selected.as_deref() == Some(crate::needs::OLDER_ROW) {
                add(
                    if app.attention.older_open {
                        "Enter collapse"
                    } else {
                        "Enter expand"
                    },
                    "Enter",
                    true,
                );
            } else if selected.is_some() {
                add("Enter open", "Enter", true);
                add("a Ack", "a", false);
                add("z Snooze", "z", false);
            }
            add(
                if app.attention.show_hidden {
                    "A Hide acked"
                } else {
                    "A Show acked"
                },
                "A",
                false,
            );
            add("u Undo", "u", false);
            add("F5 refresh", "F5", false);
        }
        Screen::Catalogs => {
            if app.catalog_len() > 0 {
                match app.catalog {
                    0 if app.catalog_live() => add("Enter save route", "Enter", true),
                    1 => add("Enter choose", "Enter", true),
                    2 => add("Enter toggle", "Enter", true),
                    3 => add("Space toggle", "Space", true),
                    _ => {}
                }
            }

            if !app.catalog_query.is_empty() {
                add("Esc clear", "Esc", false);
            } else if app.route_setting.is_some() {
                add("Esc back", "Esc", false);
            } else {
                add("F5 refresh", "F5", false);
            }
        }
        _ => {}
    }
}
