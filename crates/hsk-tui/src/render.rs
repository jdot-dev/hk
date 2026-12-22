//! Pure composition of reusable widgets from application state.
use crate::{
    app::{App, ConfirmAction, Field, Screen, Source, badge},
    graph,
    pointer::{Action, Map},
    theme::{self, Theme},
    widgets::{self as w, Strip},
};
use crossterm::event::KeyCode;
use hsk_sources::{ItemState, SourceKind};
use ratatui::{
    Frame,
    layout::Rect,
    style::Modifier,
    text::{Line, Span},
    widgets::{Paragraph, Wrap},
};
use unicode_width::UnicodeWidthStr;

pub(crate) fn draw(frame: &mut Frame<'_>, app: &App) {
    paint(frame, app, &mut Map::default());
}

pub(crate) fn paint(frame: &mut Frame<'_>, app: &App, map: &mut Map) {
    map.begin(app);
    let a = frame.area();
    let t = &app.theme;
    frame.buffer_mut().set_style(a, t.page());
    if a.width < theme::MIN_WIDTH || a.height < theme::MIN_HEIGHT {
        let text = "Please enlarge to at least 60 x 16";
        let width = a.width.min(text.width() as u16);
        w::empty(
            frame,
            Rect::new(a.x + (a.width - width) / 2, a.y + a.height / 2, width, 1),
            text,
            t,
        );
        return;
    }
    header(frame, a, app, map);
    let body = Rect::new(a.x, a.y + 4, a.width, a.height - 6);
    let mut selected_need = None;
    match app.screen {
        Screen::Fleet => fleet(frame, body, app, map),
        Screen::Compose => crate::forms::draw(frame, body, app, map),
        Screen::Catalogs => catalogs(frame, body, app, map),
        Screen::Runs => crate::run_ui::draw(frame, w::inset(body), app, map),
        Screen::NeedsYou => {
            let area = crate::quota_ui::above(frame, w::inset(body), app);
            selected_need = crate::needs::draw(frame, area, app, map);
        }
    }
    w::toast(
        frame,
        w::inset(Rect::new(a.x, a.bottom() - 2, a.width, 1)),
        &app.notice,
        app.notice_error,
        t,
    );
    if app.notice_is_attention() && !app.notice_error {
        w::attention_toast(
            frame,
            w::inset(Rect::new(a.x, a.bottom() - 2, a.width, 1)),
            &app.notice,
            t,
        );
    }
    if app.screen == Screen::Fleet {
        let detail_y = if a.width < theme::NARROW {
            body.y + body.height / 2 + 1
        } else {
            body.y
        };
        for y in detail_y..a.bottom() - 1 {
            frame.buffer_mut()[(a.right() - 1, y)]
                .set_symbol(t.vertical())
                .set_style(t.faint());
        }
    }
    if app.help || app.source_status || app.confirmation.is_some() || app.compose.picker.is_some() {
        map.begin(app);
        frame.buffer_mut().set_style(
            a,
            ratatui::style::Style::default().add_modifier(Modifier::DIM),
        );
    }
    footer(
        frame,
        w::inset(Rect::new(a.x, a.bottom() - 1, a.width, 1)),
        app,
        selected_need,
        map,
    );
    if let Some(panel) = modal_content(app, a.width) {
        let area = w::modal(frame, panel, app.overlay_scroll, t);
        let label = if app.source_status {
            "s / Esc close"
        } else if app.help {
            "? / Esc close"
        } else {
            "Esc close"
        };
        let width = label.len() as u16 + 2;
        let button = Rect::new(area.right() - width - 2, area.y, width, 1);
        crate::controls::button(
            frame,
            map,
            button,
            label,
            Action::key(KeyCode::Esc),
            t.tint(t.accent()),
        );
    } else if app.compose.picker.is_some() {
        map.begin(app);
        crate::forms::picker(frame, app, map);
    }
}

pub(crate) fn modal_content(app: &App, columns: u16) -> Option<w::Modal> {
    let t = &app.theme;
    let width = usize::from(w::modal_width(Rect::new(0, 0, columns, 1)).saturating_sub(4)).max(1);
    let wrap = |s: &str, style| {
        wrap_text(&t.clean(s), width)
            .into_iter()
            .map(move |text| Line::styled(text, style))
    };
    if app.source_status {
        let mut lines = vec![Line::styled(
            format!("paid approvals: {}  (c clears)", app.paid_approvals.len()),
            t.text(),
        )];
        for source in Source::ALL {
            if !app
                .config
                .enabled_sources
                .iter()
                .any(|n| n == source.label())
            {
                continue;
            }
            let style = if app
                .freshness
                .get(&source)
                .is_some_and(|f| f.error.is_some())
            {
                t.state(ItemState::Failed)
            } else {
                t.text()
            };
            lines.extend(
                wrap_text(&t.clean(&app.source_summary(source)), width)
                    .into_iter()
                    .map(|s| Line::styled(s, style)),
            );
        }
        for error in app.route_errors.values() {
            lines.extend(
                wrap_text(&t.clean(error), width)
                    .into_iter()
                    .map(|s| Line::styled(s, t.state(ItemState::Failed))),
            );
        }
        if let Some(error) = &app.fallback_error {
            lines.extend(
                wrap_text(&t.clean(error), width)
                    .into_iter()
                    .map(|s| Line::styled(s, t.state(ItemState::Failed))),
            );
        }
        if !app.config.env_fallback_routes.is_empty() {
            lines.extend(wrap(
                "HSK_PLAN_FALLBACK_ROUTES is deprecated; use plan_fallback_routes",
                t.state(ItemState::NeedsYou),
            ));
        }
        if let Some(warning) = hsk_sources::visibility::personal_prefix_warning(&app.config.sources)
        {
            lines.extend(wrap(
                &format!("warning: {warning}"),
                t.state(ItemState::NeedsYou),
            ));
        }
        return Some(w::Modal {
            title: "Source status",
            lines,
            pinned: vec![],
        });
    }
    if app.help {
        let lines = [
            "1 Fleet   2 Compose   3 Catalogs   4 Runs   5 Needs you",
            "F2 theme   F4 mouse   F5 refresh   s sources   Ctrl-C quit",
            "Search with /   Enter apply   Esc clear   Ctrl-U erase",
            "Fleet   F3 cards or rows   Tab source   Enter open",
            "Enter on a tmux pane or matched session switches to it",
            "h/l pan graphs   Selection survives source refreshes",
            "Compose   F6 next section   F7 expand or close preview",
            "Tab / Shift-Tab field   Enter edit   Esc finish",
            "Click a field to edit. Paste inserts plain text.",
            "Arrows move   Shift selects   Ctrl-A all   Ctrl-U clear",
            "Home / End jump   Enter for a new line in intent or prompt",
            "Click a name to inspect   Space or checkbox to attach",
            "Route and target   Enter to choose   Esc to go back",
            "Models   Choose a role to change its saved default",
            "Ctrl-R retrieve   Ctrl-G generate   Ctrl-D plan DAG",
            "Ctrl-E edit prompt   Left/Right selects a plan task",
            "F8 return to the task intent after confirmation",
            "Ctrl-P exact JSON   PgUp/PgDn scroll   Ctrl-X review",
            "Esc cancels model calls and discards late replies",
            "Type yes when asked, then press Enter to confirm",
            "Catalogs: / search, Tab catalog, Enter select, p probe",
            "Boards: space includes/removes; excluded boards stay off",
            "Runs: / name or state, PgUp/Dn page, Home/End",
            "Enter opens tasks, Esc returns, c cancels a live run after confirmation",
            "Needs you: explicit approvals only; Enter opens in Fleet",
            "a ack until new activity; z snooze 24h; Z snooze 7d",
            "u undo ack/snooze; A show acked and snoozed (dimmed)",
            "OLDER: Enter expands or collapses; a z Z u also on Fleet",
            "Leaf file tools are jailed to workdir",
            "Hermes sandbox: none enforced by HSK",
        ];
        return Some(w::Modal {
            title: "Keys",
            lines: lines.into_iter().flat_map(|s| wrap(s, t.text())).collect(),
            pinned: vec![],
        });
    }
    if let Some(c) = &app.confirmation {
        let mut lines = vec![];
        for text in c.text.lines() {
            if let Some((route, cost)) = text.rsplit_once(" [")
                && text.width() + 2 <= width
            {
                let cost = cost.trim_end_matches(']');
                lines.push(Line::from(vec![
                    Span::styled(t.clean(route), t.text()),
                    Span::raw("  "),
                    w::pill(
                        cost,
                        t.badge(match cost {
                            "free" => hsk_sources::routes::Cost::Free,
                            "local" => hsk_sources::routes::Cost::Local,
                            "paid" => hsk_sources::routes::Cost::Paid,
                            _ => hsk_sources::routes::Cost::Unknown,
                        }),
                    ),
                ]));
            } else {
                lines.extend(wrap(text, t.text()));
            }
        }
        let mut pinned = vec![Line::from(vec![
            Span::styled("Enter ", t.accent()),
            Span::styled(
                match c.action {
                    ConfirmAction::DiscardPrompt => "USE INTENT",
                    ConfirmAction::Dispatch(..) => "DISPATCH",
                    ConfirmAction::Cancel(..) => "SEND SIGTERM",
                    ConfirmAction::Request(..) => "SEND REQUEST",
                },
                t.text(),
            ),
            Span::styled("    Esc ", t.accent()),
            Span::styled("back", t.dim()),
        ])];
        if c.needs_yes {
            pinned.push(Line::styled(
                format!("Type yes > {}_", t.fit(&c.typed, width.saturating_sub(12))),
                t.text(),
            ));
        }
        return Some(w::Modal {
            title: "Confirm",
            lines,
            pinned,
        });
    }
    None
}
fn header(frame: &mut Frame<'_>, a: Rect, app: &App, map: &mut Map) {
    let t = &app.theme;
    let inner = w::inset(a);
    // Keep the attention count and the clock intact, even with a wide host name.
    let clock_width = if a.width >= 80 { 10 } else { 0 };
    let needs = app.needs_count();
    let needed = format!("5 Needs {needs}").len() as u16;
    let host_width = inner
        .width
        .saturating_sub(46 + clock_width + needed)
        .min(12);
    let prefix = if host_width < 4 {
        "HK  ".to_owned()
    } else {
        format!("HK  {}  ", t.fit(&app.host, host_width as usize))
    };
    let mut spans = vec![
        Span::styled("HK", t.accent()),
        Span::styled(prefix[2..].to_owned(), t.dim()),
    ];
    let mut x = inner.x + prefix.width() as u16;
    // The Needs you tab is always drawn; its count comes from the single rule in `needs`.
    let needs_label = crate::needs::tab_label(needs, inner.width, prefix.width() as u16);
    let needs_tab = Some((Screen::NeedsYou, needs_label.as_str()));
    for (screen, label) in [
        (Screen::Fleet, "1 Fleet"),
        (Screen::Compose, "2 Compose"),
        (Screen::Catalogs, "3 Catalogs"),
        (Screen::Runs, "4 Runs"),
    ]
    .into_iter()
    .chain(needs_tab)
    {
        let tab = match screen {
            Screen::Fleet => '1',
            Screen::Compose => '2',
            Screen::Catalogs => '3',
            Screen::Runs => '4',
            Screen::NeedsYou => '5',
        };
        map.add(
            Rect::new(x, a.y, label.width() as u16, 2),
            Action::key(KeyCode::Char(tab)),
        );
        spans.push(Span::styled(
            label.to_owned(),
            if screen == app.screen {
                t.tint(t.accent()).add_modifier(Modifier::BOLD)
            } else {
                t.dim()
            },
        ));
        spans.push(Span::raw("  "));
        if screen == app.screen {
            w::line(
                frame,
                Rect::new(x, a.y + 1, label.width() as u16, 1),
                0,
                Line::styled(t.rule().repeat(label.width()), t.accent()),
            );
        }
        x += label.width() as u16 + 2;
    }
    w::line(frame, inner, 0, Line::from(spans));
    let seconds = app.now / 1000;
    let clock = format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600 % 24,
        seconds / 60 % 60,
        seconds % 60
    );
    if a.width >= 80 {
        w::line(
            frame,
            Rect::new(a.right() - 9, a.y, 8, 1),
            0,
            Line::styled(clock, t.dim()),
        );
    }
    if app.screen == Screen::Compose {
        return crate::forms::tabs(frame, inner, app, map);
    }
    if app.screen == Screen::Catalogs {
        return catalog_tabs(frame, inner, app, map);
    }
    if app.screen != Screen::Fleet {
        return crate::controls::toolbar(frame, crate::controls::row(inner, 2), app, map);
    }
    let mut pulse = vec![];
    let mut counts = Vec::<(&'static str, usize, usize)>::new();
    // The stripe follows the visible attention order, including active filters.
    let max_cells = (inner.width / 5) as usize;
    for (i, item) in app.visible.iter().take(max_cells).enumerate() {
        map.add(
            Rect::new(inner.x + i as u16, inner.y + 2, 1, 1),
            Action::Row(i, item.key.clone()),
        );
        pulse.push(Span::styled(
            t.pulse(item.state, app.now),
            t.state(item.state),
        ));
    }
    for (index, i) in app.visible.iter().enumerate() {
        let label = app.pulse_label(i);
        if let Some((_, n, _)) = counts.iter_mut().find(|(s, _, _)| *s == label) {
            *n += 1;
        } else {
            counts.push((label, 1, index));
        }
    }
    pulse.push(Span::raw("  "));
    let mut used = pulse.iter().map(Span::width).sum::<usize>();
    let button = if app.run_focus.is_some() {
        "Esc Runs"
    } else {
        "+ Compose"
    };
    let right = inner.right() - button.len() as u16 - 2;
    let action = if app.run_focus.is_some() {
        KeyCode::Esc
    } else {
        KeyCode::Char('2')
    };
    crate::controls::button(
        frame,
        map,
        Rect::new(right, inner.y + 2, inner.right() - right, 1),
        button,
        Action::key(action),
        t.primary(),
    );
    for (label, n, index) in counts {
        let text = format!(" {label} {n} ");
        if used + text.width() + 1 > (right - inner.x) as usize {
            break;
        }
        let item = &app.visible[index];
        let at = Rect::new(inner.x + used as u16, inner.y + 2, text.width() as u16, 1);
        map.add(at, Action::Row(index, item.key.clone()));
        used += text.width() + 1;
        let style = if label == "set aside" {
            t.dim()
        } else {
            t.state(item.state)
        };
        pulse.push(Span::styled(text, t.tint(style)));
        pulse.push(Span::raw(" "));
    }
    if app.visible.is_empty() {
        pulse.push(Span::styled("fleet quiet", t.dim()));
    }
    w::line(frame, inner, 2, Line::from(pulse));
}
type Hints = &'static [(&'static str, &'static str)];

fn compose_hints(app: &App) -> Hints {
    let c = &app.compose;
    if c.picker.is_some() {
        return &[("Enter", "choose"), ("Up/Dn", "move"), ("Esc", "back")];
    }
    if c.expanded && c.busy.is_none() {
        return &[
            ("Esc", "back"),
            ("PgUp/Dn", "scroll"),
            ("Left/Right", "node"),
        ];
    }
    if let Some((_, job)) = c.busy {
        return if job == "launching" {
            &[("4", "runs")]
        } else {
            &[("Esc", "cancel")]
        };
    }
    match c.field {
        Field::Intent | Field::Prompt if app.editing => &[
            ("Esc", "done"),
            ("Enter", "newline"),
            ("Tab", "field"),
            ("^A", "select all"),
        ],
        _ if app.editing => &[("Enter", "done"), ("Tab", "field"), ("Esc", "done")],
        Field::Models => &[("Enter", "pick model"), ("Up/Dn", "role"), ("Tab", "field")],
        Field::Target => &[("Enter", "pick target"), ("Tab", "field")],
        Field::Route => &[("Enter", "pick route"), ("Tab", "field")],
        Field::Provider if !c.provider.is_empty() => &[("Enter", "clear"), ("Tab", "field")],
        Field::Provider => &[("Enter", "pick route"), ("Tab", "field")],
        Field::Judge => &[("Enter", "pick judge"), ("Del", "clear"), ("Tab", "field")],
        Field::Query | Field::Collection => {
            &[("Enter", "edit"), ("^R", "retrieve"), ("Tab", "field")]
        }
        Field::Snippets | Field::Skills => {
            &[("Space", "toggle"), ("Tab", "field"), ("Up/Dn", "select")]
        }
        Field::Prompt if c.draft.is_some() => &[("Enter", "edit"), ("Left/Right", "node")],
        Field::Prompt => &[("Enter", "edit"), ("Tab", "field")],
        _ => &[("Enter", "edit"), ("Tab", "field"), ("F6", "section")],
    }
}

fn footer(
    frame: &mut Frame<'_>,
    a: Rect,
    app: &App,
    selected_need: Option<crate::needs::Row>,
    map: &mut Map,
) {
    let t = &app.theme;
    let overlay =
        app.source_status || app.help || app.confirmation.is_some() || app.compose.picker.is_some();
    let acked = (
        "A",
        if app.attention.show_hidden {
            "hide acked"
        } else {
            "show acked"
        },
    );
    let keys: &[(&str, &str)] = match app.screen {
        _ if app.source_status => &[("Esc", "close"), ("c", "clear approvals")],
        _ if app.help => &[("Esc", "close"), ("PgUp/Dn", "page"), ("Home/End", "jump")],
        _ if app.confirmation.is_some() => &[("Esc", "back")],
        _ if app.filtering => &[("Enter", "apply"), ("Esc", "clear"), ("^U", "erase")],
        Screen::Fleet if app.run_focus.is_some() && !app.filter.is_empty() => {
            &[("Esc", "clear"), ("/", "filter"), ("Enter", "open")]
        }
        Screen::Fleet if app.run_focus.is_some() && app.filter.is_empty() => &[
            ("Esc", "runs"),
            ("Enter", "open"),
            ("/", "filter"),
            ("h/l", "pan"),
        ],
        Screen::Fleet if !app.filter.is_empty() => &[
            ("Esc", "clear"),
            ("Enter", "open"),
            ("/", "filter"),
            ("Tab", "source"),
        ],
        Screen::Fleet
            if app
                .visible
                .get(app.selected)
                .is_some_and(crate::needs::is_attention) =>
        {
            &[
                ("Enter", "open"),
                ("a", "ack"),
                ("z", "snooze"),
                ("/", "filter"),
                ("Tab", "source"),
            ]
        }
        Screen::Fleet => &[
            ("Enter", "open"),
            ("/", "filter"),
            ("Tab", "source"),
            ("h/l", "pan"),
        ],
        Screen::Compose => compose_hints(app),
        Screen::Catalogs if app.catalog_len() == 0 && !app.catalog_query.is_empty() => {
            &[("Esc", "clear"), ("/", "search"), ("Tab", "catalog")]
        }
        Screen::Catalogs if app.catalog_len() == 0 => &[("Tab", "catalog"), ("F5", "refresh")],
        Screen::Catalogs if app.catalog == 3 => {
            &[("Space", "toggle"), ("/", "filter"), ("Tab", "catalog")]
        }
        Screen::Catalogs if app.catalog == 2 => {
            &[("Enter", "toggle"), ("/", "search"), ("Tab", "catalog")]
        }
        Screen::Catalogs if app.catalog == 1 => {
            &[("Enter", "choose"), ("/", "search"), ("Tab", "catalog")]
        }
        Screen::Catalogs if !app.catalog_live() => {
            &[("F5", "refresh"), ("/", "search"), ("Tab", "catalog")]
        }
        Screen::Catalogs => &[
            ("/", "search"),
            ("Tab", "catalog"),
            ("Enter", "choose"),
            ("p", "probe"),
        ],
        Screen::Runs if app.run_indices.is_empty() && !app.run_query.is_empty() => {
            &[("Esc", "clear"), ("/", "search")]
        }
        Screen::Runs if app.run_indices.is_empty() => &[("2", "compose"), ("F5", "refresh")],
        Screen::Runs if !app.run_query.is_empty() => &[
            ("Enter", "tasks"),
            ("Esc", "clear"),
            ("/", "search"),
            ("PgUp/Dn", "page"),
        ],
        Screen::Runs if app.run_at(app.run_selected).is_some_and(|run| run.live()) => &[
            ("Enter", "tasks"),
            ("/", "search"),
            ("c", "cancel"),
            ("PgUp/Dn", "page"),
        ],
        Screen::Runs => &[("Enter", "tasks"), ("/", "search"), ("PgUp/Dn", "page")],
        Screen::NeedsYou => match selected_need {
            None => &[("1", "fleet"), ("F5", "refresh"), acked, ("u", "undo")],
            Some(crate::needs::Row::Older { open, .. }) => &[
                ("Enter", if open { "collapse" } else { "expand" }),
                acked,
                ("u", "undo"),
            ],
            _ => &[
                ("Enter", "open"),
                ("a", "ack"),
                ("z/Z", "snooze 1d/7d"),
                ("u", "undo"),
                acked,
            ],
        },
    };
    let (cx, cx_style) = crate::quota_ui::footer(app, a.width < theme::NARROW);
    let mut quota = String::new();
    if let Some(gpu) = app.gpu_summary() {
        quota.push_str(&format!(" gpu {gpu}"));
    }
    let enabled = Source::ALL.into_iter().filter(|s| {
        app.config
            .enabled_sources
            .iter()
            .any(|name| name == s.label())
    });
    let metrics = (cx.width() + quota.width()).min(a.width as usize) as u16;
    let dots = enabled.clone().count() as u16;
    let show_dots = a.width.saturating_sub(dots + metrics) >= 40;
    let health_width = metrics + if show_dots { dots } else { 0 };
    let mut spans = vec![];
    let mut used = 0;
    let suppress_shortcuts = overlay || app.filtering || app.editing;
    let controls: &[(&str, &str)] = if suppress_shortcuts {
        &[]
    } else if app.screen == Screen::Compose {
        &[("?", "help"), ("^C", "quit")]
    } else {
        &[("?", "help"), ("q", "quit")]
    };
    let available = usize::from(a.width.saturating_sub(health_width + 1));
    let reserve = controls
        .iter()
        .map(|(k, v)| k.len() + v.len() + 3)
        .sum::<usize>();
    let extra: &[(&str, &str)] = if suppress_shortcuts {
        &[]
    } else {
        &[("s", "sources"), ("F2", "theme")]
    };
    for (key, label) in keys.iter().chain(extra) {
        let size = key.len() + label.len() + 3;
        if used + size + reserve > available && used > 0 {
            break;
        }
        let rect = Rect::new(a.x + used as u16, a.y, (size - 2) as u16, 1);
        if let Some(action) = crate::controls::hint(app, key) {
            map.add(rect, action);
        }
        used += size;
        spans.push(Span::styled(
            format!("{key} "),
            t.accent().add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(format!("{label}  "), t.dim()));
    }
    for (key, label) in controls {
        let size = key.len() + label.len() + 3;
        if used + size > available {
            break;
        }
        let rect = Rect::new(a.x + used as u16, a.y, (size - 2) as u16, 1);
        if let Some(action) = crate::controls::hint(app, key) {
            map.add(rect, action);
        }
        used += size;
        spans.push(Span::styled(
            format!("{key} "),
            t.accent().add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(format!("{label}  "), t.dim()));
    }
    w::line(
        frame,
        Rect::new(a.x, a.y, a.width.saturating_sub(health_width + 1), 1),
        0,
        Line::from(spans),
    );
    if !overlay {
        map.add(
            Rect::new(a.right() - health_width, a.y, health_width, 1),
            Action::key(KeyCode::Char('s')),
        );
    }
    let mut health = vec![];
    for source in enabled.filter(|_| show_dots) {
        let state = match app.freshness.get(&source) {
            Some(f) if f.error.is_some() => ItemState::Failed,
            Some(_) if app.stale(source) => ItemState::Waiting,
            Some(_) => ItemState::Running,
            None => ItemState::Idle,
        };
        health.push(Span::styled(t.health(state), t.state(state)));
    }
    health.push(Span::styled(cx, cx_style));
    health.push(Span::styled(quota, t.dim()));
    w::line(
        frame,
        Rect::new(a.right() - health_width, a.y, health_width, 1),
        0,
        Line::from(health),
    );
}
fn split(frame: &mut Frame<'_>, a: Rect, t: &Theme, narrow: bool) -> (Rect, Rect) {
    if narrow {
        let height = a.height / 2;
        let top = Rect::new(a.x, a.y, a.width, height);
        let bottom = Rect::new(
            a.x,
            a.y + height + 1,
            a.width,
            a.height.saturating_sub(height + 1),
        );
        w::rule(frame, w::inset(a), height, "", t);
        (w::inset(top), w::inset(bottom))
    } else {
        let width = theme::list_width(a.width);
        let right = Rect::new(
            a.x + width + 2,
            a.y,
            a.width.saturating_sub(width + 2),
            a.height,
        );
        for y in 0..=a.height {
            w::line(
                frame,
                Rect::new(a.x + width, a.y + y, 1, 1),
                0,
                Line::styled(t.vertical(), t.faint()),
            );
        }
        (
            w::inset(Rect::new(a.x, a.y, width, a.height)),
            w::inset(right),
        )
    }
}
fn fleet(frame: &mut Frame<'_>, area: Rect, app: &App, map: &mut Map) {
    let t = &app.theme;
    let (list, mut detail) = split(frame, area, t, area.width < theme::NARROW);
    detail.width = detail.width.saturating_sub(1);
    let label = if app.run_focus.is_some() {
        format!(
            "Runs / {}",
            app.focused_run_title().unwrap_or("unavailable")
        )
    } else {
        "Fleet".to_owned()
    };
    let chip = w::pill(app.source_filter(), t.tint(t.dim()));
    let step = app.fleet_row_height(list.height);
    let chip_width = chip.width() as u16;
    let mut available = list.width.saturating_sub(chip_width);
    let source_x = list.x + available;
    if list.height >= 8 && !app.filtering {
        let mode = if step == 2 { "F3 rows" } else { "F3 cards" };
        let width = mode.len() as u16 + 2;
        available = available.saturating_sub(width + 1);
        crate::controls::button(
            frame,
            map,
            Rect::new(list.x + available, list.y, width, 1),
            mode,
            Action::key(KeyCode::F(3)),
            t.tint(t.accent()),
        );
    }
    w::search_rule(
        frame,
        Rect {
            width: available,
            ..list
        },
        &label,
        &app.filter,
        app.filtering,
        t,
    );
    w::line(
        frame,
        Rect::new(
            list.right() - chip.width() as u16,
            list.y,
            chip.width() as u16,
            1,
        ),
        0,
        Line::from(chip),
    );
    map.add(
        Rect::new(list.x, list.y, available, 1),
        Action::key(KeyCode::Char('/')),
    );
    if app.run_focus.is_none() {
        map.add(
            Rect::new(source_x, list.y, chip_width, 1),
            Action::key(KeyCode::Tab),
        );
    }
    frame.buffer_mut().set_style(detail, t.panel());
    let mut y = 1 + crate::quota_ui::draw(frame, list, 1, app);
    let mut previous = None;
    for (index, item) in app.visible.iter().enumerate().skip(app.fleet_scroll) {
        let source = Source::of(item.source);
        let group = app.group_name(item);
        if previous != Some(group) {
            if y + step >= list.height {
                break;
            }
            let count = app
                .visible
                .iter()
                .filter(|i| app.group_name(i) == group)
                .count();
            w::heading(
                frame,
                list,
                y,
                group,
                count,
                app.visible
                    .iter()
                    .filter(|i| app.group_name(i) == group)
                    .map(|i| Source::of(i.source))
                    .filter(|s| app.stale(*s))
                    .map(|s| {
                        app.now
                            .saturating_sub(app.freshness.get(&s).map(|f| f.at).unwrap_or(app.now))
                    })
                    .max(),
                t,
            );
            y += 1;
            previous = Some(group);
        }
        if y + step > list.height {
            break;
        }
        let rect = Rect::new(list.x, list.y + y, list.width, step);
        map.add(rect, Action::Row(index, item.key.clone()));
        crate::needs::fleet_strip(
            frame,
            rect,
            Strip {
                item,
                selected: index == app.selected,
                stale: app.stale(source),
                times: app
                    .activity
                    .get(&item.key)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                now: app.now,
                elapsed: app.now.saturating_sub(app.selection_at),
            },
            app,
        );
        y += step;
    }
    if app.visible.is_empty() {
        w::empty(
            frame,
            Rect::new(list.x, list.y + y, list.width, 2),
            if !app.filter.is_empty() {
                "No matches.  Esc clears the filter"
            } else if app.run_focus.is_some() {
                "Run unavailable.  Esc returns to Runs"
            } else {
                "No fleet items.  2 compose  4 past runs"
            },
            t,
        );
        y += 3;
    }
    for source in Source::ALL
        .into_iter()
        .filter(|s| app.config.enabled_sources.iter().any(|n| n == s.label()))
    {
        if y >= list.height {
            break;
        }
        let (text, style) = match app.freshness.get(&source) {
            Some(f) if f.error.is_some() => (
                format!(
                    "{} {}: {}",
                    t.glyph(ItemState::Failed, app.now),
                    source.label(),
                    f.error.as_deref().unwrap_or_default()
                ),
                t.state(ItemState::Failed),
            ),
            None => (
                format!(
                    "{} {} loading",
                    t.glyph(ItemState::Running, app.now),
                    source.label()
                ),
                t.faint(),
            ),
            Some(_) => continue,
        };
        w::line(
            frame,
            list,
            y,
            Line::styled(t.fit(&text, list.width as usize), style),
        );
        y += 1;
    }
    fleet_detail(frame, detail, app);
    if let Some(item) = app.visible.get(app.selected) {
        let width = 12;
        let text_width = item.title.width()
            + if app.detail.accepted == Some(true) {
                11
            } else {
                0
            };
        if text_width + width < detail.width as usize {
            crate::controls::button(
                frame,
                map,
                Rect::new(detail.right() - width as u16, detail.y, width as u16, 1),
                "Enter open",
                Action::Selected(KeyCode::Enter, item.key.clone()),
                t.tint(t.accent()),
            );
        }
    }
}
fn fleet_detail(frame: &mut Frame<'_>, area: Rect, app: &App) {
    let t = &app.theme;
    let Some(item) = app.visible.get(app.selected) else {
        w::empty(
            frame,
            area,
            "Select an item to inspect activity and evidence.",
            t,
        );
        return;
    };
    w::line(
        frame,
        area,
        0,
        Line::from(vec![
            Span::styled(
                t.fit(
                    &item.title,
                    area.width
                        .saturating_sub(if app.detail.accepted == Some(true) {
                            11
                        } else {
                            0
                        }) as usize,
                ),
                t.text().add_modifier(Modifier::BOLD),
            ),
            if app.detail.accepted == Some(true) {
                w::pill("accepted", t.state(ItemState::Done))
            } else {
                Span::raw("")
            },
        ]),
    );
    let mut facts = vec![
        (
            "state",
            format!(
                "{} {}",
                t.glyph(item.state, app.now),
                theme::state_name(item.state)
            ),
        ),
        (
            "source",
            format!(
                "{} · owner {}",
                theme::source_name(item.source),
                item.origin.owner.as_deref().unwrap_or("unrecorded")
            ),
        ),
        (
            "route",
            app.detail
                .facts
                .get("route")
                .cloned()
                .unwrap_or_else(|| item.detail.clone()),
        ),
    ];
    for label in ["served", "turns", "tokens", "started", "wall", "workdir"] {
        facts.push((
            label,
            app.detail
                .facts
                .get(label)
                .cloned()
                .unwrap_or_else(|| "?".into()),
        ));
    }
    let served_lines = if app.detail.multiple_models {
        let lines = wrap_text(
            &t.clean(&facts[3].1),
            area.width.saturating_sub(10).max(1) as usize,
        );
        let len = lines.len();
        facts.splice(
            3..4,
            lines
                .into_iter()
                .enumerate()
                .map(|(i, line)| (if i == 0 { "served" } else { "" }, line)),
        );
        len
    } else {
        1
    };
    let count = if area.height < 14 {
        if item.source == SourceKind::HskTask {
            3 + served_lines
        } else {
            2
        }
    } else {
        facts.len()
    }
    .min(area.height.saturating_sub(1) as usize);
    w::facts(
        frame,
        Rect::new(area.x, area.y + 1, area.width, count as u16),
        &facts[..count],
        t,
    );
    if (app.detail.model_mismatch || app.detail.multiple_models) && count > 3 {
        for (index, (_, value)) in facts
            .iter()
            .enumerate()
            .skip(3)
            .take(served_lines.min(count - 3))
        {
            w::line(
                frame,
                area,
                index as u16 + 1,
                Line::from(vec![
                    Span::styled(
                        t.pad(if index == 3 { "served" } else { "" }, 8, true),
                        t.state(ItemState::NeedsYou),
                    ),
                    Span::raw("  "),
                    Span::styled(
                        t.fit(
                            &format!(
                                "{value}{}",
                                if app.detail.multiple_models {
                                    ""
                                } else {
                                    " (mismatch)"
                                }
                            ),
                            area.width.saturating_sub(10) as usize,
                        ),
                        t.state(ItemState::NeedsYou),
                    ),
                ]),
            );
        }
    }
    let compact_graph = area.height < 14 && !app.detail.graph.is_empty();
    let mut y = count as u16 + if compact_graph { 1 } else { 2 };
    if !app.detail.checks.is_empty() {
        w::rule(frame, area, y, "acceptance", t);
        y += 1;
        for check in &app.detail.checks {
            let glyph = if check.outcome == hsk_types::AcceptanceOutcome::Inconclusive {
                "?"
            } else if t.ascii {
                if check.passed { "+" } else { "x" }
            } else if check.passed {
                "✓"
            } else {
                "✗"
            };
            let text = format!(
                "{glyph} {}{}",
                check.kind,
                if check.reasons.is_empty() {
                    String::new()
                } else {
                    format!(": {}", check.reasons.join("; "))
                }
            );
            for line in wrap_text(&t.clean(&text), area.width.max(1) as usize) {
                if y >= area.height {
                    return;
                }
                w::line(
                    frame,
                    area,
                    y,
                    Line::styled(
                        line,
                        t.state(if check.passed {
                            ItemState::Done
                        } else {
                            ItemState::NeedsYou
                        }),
                    ),
                );
                y += 1;
            }
        }
    }
    w::rule(frame, area, y, "activity", t);
    y += 1;
    let remaining = area.height.saturating_sub(y);
    let activity_height = if compact_graph {
        remaining
    } else if !app.detail.graph.is_empty() {
        graph::layout(&app.detail.graph)
            .height
            .saturating_add(1)
            .min(remaining.saturating_sub(4))
    } else {
        remaining.saturating_sub(4).min(6)
    };
    let activity = Rect::new(area.x, area.y + y, area.width, activity_height);
    if !app.detail.graph.is_empty() {
        graph::draw(
            frame,
            activity,
            &app.detail.graph,
            t,
            app.now,
            app.graph_scroll,
            None,
        );
    } else if app.detail.activity.is_empty() {
        w::empty(
            frame,
            activity,
            item.attention
                .as_deref()
                .unwrap_or("No structured events yet."),
            t,
        );
    } else {
        let lines: Vec<_> = app
            .detail
            .activity
            .lines()
            .map(|s| {
                let s = t.clean(s);
                let (time, rest) = s.split_once("  ").unwrap_or(("", &s));
                Line::from(vec![
                    Span::styled(format!("{time}  "), t.dim()),
                    Span::styled(
                        t.fit(
                            rest,
                            area.width.saturating_sub(time.width() as u16 + 2) as usize,
                        ),
                        if rest.contains("failed") || rest.contains("error") {
                            t.state(ItemState::Failed)
                        } else {
                            t.text()
                        },
                    ),
                ])
            })
            .collect();
        frame.render_widget(Paragraph::new(lines), activity);
    }
    if compact_graph {
        return;
    }
    y += activity_height;
    w::rule(frame, area, y, "evidence", t);
    y += 1;
    let height = area.height.saturating_sub(y + 2);
    if app.detail.evidence.is_empty() {
        w::empty(
            frame,
            Rect::new(area.x, area.y + y, area.width, height),
            "No result or receipt yet.",
            t,
        );
    } else {
        frame.render_widget(
            Paragraph::new(t.clean(&app.detail.evidence))
                .style(t.text())
                .wrap(Wrap { trim: false }),
            Rect::new(area.x, area.y + y, area.width, height),
        );
    }
    if let Some(hint) = &item.open_hint {
        w::line(
            frame,
            area,
            area.height.saturating_sub(1),
            Line::from(vec![
                Span::styled("enter ", t.accent()),
                Span::styled(
                    t.fit(hint, area.width.saturating_sub(6) as usize),
                    t.accent(),
                ),
            ]),
        );
    }
    crate::jump::detail_line(frame, area, app, item);
}

/// Read only the selected worker's public decision. Private judge criteria, attachments and
/// route configuration are never inputs to this display.
fn decision(text: &str) -> Option<&str> {
    let mut lines = text.lines().map(str::trim).filter(|s| !s.is_empty());
    while let Some(line) = lines.next() {
        let line = line.trim_start_matches('#').trim_start();
        let (label, value) = line.split_once(':').unwrap_or((line, ""));
        if label.eq_ignore_ascii_case("decision") || label.eq_ignore_ascii_case("goal") {
            return if value.trim().is_empty() {
                lines.next().filter(|s| !s.starts_with('#'))
            } else {
                Some(value.trim())
            };
        }
    }
    None
}

/// Show exactly which structural checks the editable worker text will request. The
/// supervisor evaluates them only after the run. The prompt below remains scrollable.
fn worker_preview(frame: &mut Frame<'_>, mut area: Rect, text: &str, app: &App, map: &mut Map) {
    let c = &app.compose;
    let t = &app.theme;
    let node = c.draft.as_ref().and_then(|d| d.nodes.get(c.node));
    let field = if node.is_some() || !c.generated.trim().is_empty() {
        Field::Prompt
    } else {
        Field::Intent
    };
    let path = node
        .and_then(|n| n.output_file.clone())
        .or_else(|| hsk_plan::output_file(text));
    let checks = hsk_plan::prompt_acceptance(text, path.as_deref());
    let sections = hsk_plan::required_sections(text);
    let verified = checks
        .iter()
        .any(|check| matches!(check, hsk_types::AcceptCheck::MarkdownSection { .. }));
    let terminal = !c
        .draft
        .iter()
        .flat_map(|d| &d.nodes)
        .any(|n| node.is_some_and(|current| n.depends_on.contains(&current.id)));
    let mut row = |label: &str, value: &str, edit: Option<usize>| {
        if area.height <= 1 {
            return;
        }
        w::line(
            frame,
            area,
            0,
            Line::from(vec![
                Span::styled(
                    format!("{label:<10}"),
                    if edit.is_some() { t.accent() } else { t.dim() },
                ),
                Span::styled(t.fit(value, area.width.saturating_sub(10).into()), t.text()),
            ]),
        );
        if let Some(offset) = edit {
            map.add(crate::controls::row(area, 0), Action::Caret(field, offset));
        }
        area.y += 1;
        area.height -= 1;
    };
    if let Some(goal) = decision(text) {
        row(
            "Decision",
            &hsk_sources::cron::safe_error(goal),
            text.find(goal),
        );
    }
    if !sections.is_empty() {
        row(
            "Sections",
            &sections.join(", "),
            crate::input::sections_at(text),
        );
    }
    let content = if verified {
        "File + headings + section text"
    } else if !sections.is_empty() {
        "Sections need Markdown output"
    } else if checks.is_empty() {
        "No file checks"
    } else {
        "File size + placeholders"
    };
    row("Checks", content, None);
    let review = if !terminal || app.config.judge_route.is_empty() {
        "No fact review"
    } else if path.is_none() {
        "Judge needs an output file"
    } else {
        "Model judge requested"
    };
    row("Facts", review, None);
    preview_text(frame, area, text, app, map);
}

pub(crate) fn preview(frame: &mut Frame<'_>, preview: Rect, app: &App, map: &mut Map) {
    let t = &app.theme;
    let c = &app.compose;
    let exact = c.preview.is_some() && c.preview_open;
    let title = if exact {
        "Exact TaskSpec JSON"
    } else if c.draft.is_some() {
        "Planned DAG"
    } else if !c.generated.trim().is_empty() {
        "Custom prompt"
    } else {
        "Live prompt"
    };
    w::line(
        frame,
        preview,
        0,
        Line::styled(title, t.accent().add_modifier(Modifier::BOLD)),
    );
    if !exact && c.busy.is_none() && (c.draft.is_some() || !c.generated.is_empty()) {
        crate::controls::button(
            frame,
            map,
            Rect::new(preview.right() - 9, preview.y, 9, 1),
            "Edit ^E",
            Action::ctrl('e'),
            t.tint(t.accent()),
        );
    }
    let mut y = 1;
    if let Some((_, label)) = c.busy {
        w::line(
            frame,
            preview,
            y,
            Line::styled(
                t.fit(
                    &format!(
                        "{} {label} / {} / {}s",
                        t.glyph(ItemState::Running, app.now),
                        if label == "planning DAG" {
                            &app.config.plan_route
                        } else {
                            &app.config.prompt_route
                        },
                        app.now.saturating_sub(app.busy_at) / 1000
                    ),
                    preview.width as usize,
                ),
                t.state(ItemState::Running),
            ),
        );
        y += 1;
    }
    if let Some(json) = c.preview.as_ref().filter(|_| c.preview_open) {
        preview_text(
            frame,
            Rect::new(
                preview.x,
                preview.y + y,
                preview.width,
                preview.height.saturating_sub(y),
            ),
            json,
            app,
            map,
        );
    } else if let Some(d) = &c.draft {
        let nodes: Vec<_> = d
            .nodes
            .iter()
            .map(|n| graph::Node {
                id: n.id.clone(),
                depends: n.depends_on.clone(),
                state: ItemState::Waiting,
            })
            .collect();
        let layout = graph::layout(&nodes);
        let levels = if layout.table {
            graph::depths(&nodes).into_iter().max().map_or(0, |d| d + 1)
        } else {
            layout.nodes.iter().map(|n| n.depth + 1).max().unwrap_or(0)
        };
        let profile = app.profile_route();
        let routes = d
            .nodes
            .iter()
            .map(|n| {
                profile
                    .as_ref()
                    .map_or_else(|| app.node_route(n), |r| r.model.as_str())
            })
            .map(|r| if r.is_empty() { "unset" } else { r })
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
            .join(", ");
        let summary = format!(
            "{} tasks {} {levels} levels {} routes: {routes}",
            d.nodes.len(),
            if t.ascii { "/" } else { "·" },
            if t.ascii { "/" } else { "·" }
        );
        w::line(
            frame,
            preview,
            y,
            Line::styled(t.fit(&summary, preview.width as usize), t.dim()),
        );
        y += 1;
        if preview.height < 13
            && let Some(n) = d.nodes.get(c.node)
        {
            w::rule(frame, preview, y, &format!("{} / prompt", n.id), t);
            y += 1;
            worker_preview(
                frame,
                Rect::new(
                    preview.x,
                    preview.y + y,
                    preview.width,
                    preview.height.saturating_sub(y),
                ),
                &n.prompt,
                app,
                map,
            );
            return;
        }
        y += 1;
        let height = layout
            .height
            .saturating_add(u16::from(layout.width > preview.width))
            .min(preview.height.saturating_sub(y + 9));
        let graph_area = Rect::new(preview.x, preview.y + y, preview.width, height);
        graph::draw(
            frame,
            graph_area,
            &nodes,
            t,
            app.now,
            app.graph_scroll,
            Some(c.node),
        );
        let offset = app
            .graph_scroll
            .min(layout.width.saturating_sub(preview.width));
        for p in &layout.nodes {
            let left = p.x.saturating_sub(offset);
            let right = (p.x + p.width).saturating_sub(offset).min(graph_area.width);
            if left < right && p.y < height {
                map.add(
                    Rect::new(graph_area.x + left, graph_area.y + p.y, right - left, 1),
                    Action::PlanNode(p.index, nodes[p.index].id.clone()),
                );
            }
        }
        y += height;
        if let Some(n) = d.nodes.get(c.node) {
            w::rule(frame, preview, y, &format!("{} / prompt", n.id), t);
            y += 1;
            let tools = n
                .tools
                .iter()
                .map(|tool| {
                    serde_json::to_value(tool)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_owned))
                        .unwrap_or_default()
                })
                .collect::<Vec<_>>()
                .join(", ");
            w::line(
                frame,
                preview,
                y,
                Line::styled(
                    t.fit(
                        &format!("tools  {}", if tools.is_empty() { "none" } else { &tools }),
                        preview.width as usize,
                    ),
                    t.dim(),
                ),
            );
            y += 1;
            let route = profile
                .as_ref()
                .map_or_else(|| app.node_route(n), |r| r.model.as_str());
            let cost = app.cost(route);
            let (label, style) = if profile.is_some() {
                ("profile", t.tint(t.dim()))
            } else {
                (badge(cost), t.badge(cost))
            };
            map.add(
                crate::controls::row(preview, y),
                Action::Field(Field::Route),
            );
            w::line(
                frame,
                preview,
                y,
                Line::from(vec![
                    Span::styled("route  ", t.dim()),
                    Span::styled(
                        t.fit(
                            if route.is_empty() { "unset" } else { route },
                            preview.width.saturating_sub(10 + label.len() as u16) as usize,
                        ),
                        t.text(),
                    ),
                    Span::raw(" "),
                    w::pill(label, style),
                ]),
            );
            y += 1;
            worker_preview(
                frame,
                Rect::new(
                    preview.x,
                    preview.y + y,
                    preview.width,
                    preview.height.saturating_sub(y),
                ),
                &n.prompt,
                app,
                map,
            );
        }
    } else {
        let text = c.single_prompt();
        let mut a = Rect::new(
            preview.x,
            preview.y + y,
            preview.width,
            preview.height.saturating_sub(y),
        );
        if c.busy.is_none() && a.height >= 15 {
            let settings = Rect::new(a.x, a.bottom() - 7, a.width, 7);
            crate::forms::settings(frame, settings, app, map);
            a.height -= 8;
        }
        if text.trim().is_empty() {
            w::line(
                frame,
                a,
                1,
                Line::styled(
                    "Start with the result you want.",
                    t.text().add_modifier(Modifier::BOLD),
                ),
            );
            for (i, step) in [
                "Enter a task and check the project path.",
                "Choose a model or a Hermes profile.",
                "Add notes and skills in Context.",
                "Review the request before it runs.",
            ]
            .iter()
            .enumerate()
            {
                let text = format!("{}   {step}", i + 1);
                w::line(
                    frame,
                    a,
                    i as u16 + 3,
                    Line::styled(t.fit(&text, a.width as usize), t.dim()),
                );
            }
        } else {
            worker_preview(frame, a, text, app, map);
        }
    }
}

/// Keep the last page visible, including when the window is resized. JSON
/// retains its indentation. Prose wraps at word boundaries for easier reading.
pub(crate) fn preview_text(
    frame: &mut Frame<'_>,
    area: Rect,
    text: &str,
    app: &App,
    map: &mut Map,
) {
    if area.is_empty() {
        return;
    }
    let t = &app.theme;
    let text = t.clean(text);
    let lines = if app.compose.preview_open && app.compose.preview.is_some() {
        let view =
            crate::input::TextView::new(&text, 0, Field::Prompt, area.width, area.height, t.ascii);
        view.rows
            .into_iter()
            .map(|r| text[r].to_owned())
            .collect::<Vec<_>>()
    } else {
        wrap_text(&text, usize::from(area.width))
    };
    let limit = lines
        .len()
        .saturating_sub(usize::from(area.height))
        .min(u16::MAX as usize) as u16;
    map.scroll_limit = Some(limit);
    let offset = app.compose.scroll.min(limit);
    for (row, line) in lines
        .into_iter()
        .skip(offset as usize)
        .take(area.height as usize)
        .enumerate()
    {
        w::line(frame, area, row as u16, Line::styled(line, t.text()));
    }
    if limit > 0 {
        let y = u32::from(area.height - 1) * u32::from(offset) / u32::from(limit);
        frame.buffer_mut()[(area.right(), area.y + y as u16)]
            .set_symbol(t.rail(true))
            .set_style(t.accent());
    }
}
fn wrap_text(s: &str, width: usize) -> Vec<String> {
    let mut out = vec![];
    for line in s.split('\n') {
        let mut part = String::new();
        for word in line.split_inclusive(' ') {
            if part.width() + word.trim_end().width() > width && !part.is_empty() {
                out.push(part.trim_end().to_owned());
                part.clear();
            }
            for c in word.chars() {
                if part.width() + unicode_width::UnicodeWidthChar::width(c).unwrap_or(0) > width {
                    out.push(std::mem::take(&mut part));
                }
                if !part.is_empty() || c != ' ' {
                    part.push(c);
                }
            }
        }
        out.push(part.trim_end().to_owned());
    }
    out
}
fn catalogs(frame: &mut Frame<'_>, area: Rect, app: &App, map: &mut Map) {
    let t = &app.theme;
    let (list, detail) = split(frame, area, t, area.width < theme::NARROW);
    map.add(
        crate::controls::row(list, 0),
        Action::key(KeyCode::Char('/')),
    );
    frame.buffer_mut().set_style(detail, t.panel());
    crate::controls::toolbar(frame, crate::controls::row(list, 1), app, map);
    let count = app.catalog_len();
    let noun = if count == 1 { "match" } else { "matches" };
    w::search_rule(
        frame,
        list,
        &format!(
            "{} / {count} {noun}",
            app.route_setting.map(|s| s.name()).unwrap_or("Catalog")
        ),
        &app.catalog_query,
        app.filtering,
        t,
    );
    if count == 0 {
        w::empty(
            frame,
            Rect::new(
                list.x,
                list.y + 2,
                list.width,
                list.height.saturating_sub(2),
            ),
            "No catalog matches. / search   F5 refresh",
            t,
        );
        w::empty(frame, detail, "Select an entry to inspect its details.", t);
        return;
    }
    let capacity = list.height.saturating_sub(2) as usize;
    let rows: Vec<(String, Option<hsk_sources::routes::Cost>, bool)> = match app.catalog {
        0 => app
            .route_indices
            .iter()
            .skip(app.catalog_scroll)
            .take(capacity)
            .map(|i| {
                let r = &app.routes[*i];
                (
                    r.id.clone(),
                    Some(r.cost),
                    app.config.sources.pinned_routes.contains(&r.id),
                )
            })
            .collect(),
        1 => app
            .filtered_profiles()
            .iter()
            .skip(app.catalog_scroll)
            .take(capacity)
            .map(|p| (p.name.clone(), None, false))
            .collect(),
        3 => app
            .filtered_boards()
            .iter()
            .skip(app.catalog_scroll)
            .take(capacity)
            .map(|b| {
                (
                    if hsk_sources::kanban::excluded(b, &app.config.sources.exclude_boards) {
                        format!("{b}  excluded")
                    } else {
                        (*b).clone()
                    },
                    None,
                    hsk_sources::kanban::excluded(b, &app.config.sources.boards)
                        && !hsk_sources::kanban::excluded(b, &app.config.sources.exclude_boards),
                )
            })
            .collect(),
        _ => app
            .filtered_skills()
            .iter()
            .skip(app.catalog_scroll)
            .take(capacity)
            .map(|s| (s.name.clone(), None, app.compose.skills.contains(&s.name)))
            .collect(),
    };
    for (y, (name, cost, marked)) in rows.iter().enumerate() {
        let index = app.catalog_scroll + y;
        let selected = index == app.catalog_selected;
        let style = if app.catalog == 3 && name.ends_with("  excluded") {
            t.dim().add_modifier(Modifier::DIM)
        } else if selected {
            t.selected(app.now.saturating_sub(app.selection_at))
        } else {
            t.text()
        };
        let row = Rect::new(list.x, list.y + y as u16 + 2, list.width, 1);
        let badge_width = cost.map_or(0, |cost| badge(cost).len() + 3);
        let mut spans = vec![
            Span::styled(
                format!("{}{} ", t.rail(selected), if *marked { "*" } else { " " }),
                if selected { t.accent() } else { t.faint() },
            ),
            Span::styled(
                t.pad(
                    name,
                    list.width.saturating_sub(3 + badge_width as u16) as usize,
                    false,
                ),
                if selected {
                    style.add_modifier(Modifier::BOLD)
                } else {
                    style
                },
            ),
        ];
        if let Some(cost) = cost {
            spans.push(Span::raw(" "));
            spans.push(w::pill(badge(*cost), t.badge(*cost)));
        }
        if let Some(key) = app.catalog_key(index) {
            map.add(row, Action::Row(index, key));
        }
        w::line(frame, row, 0, Line::from(spans).style(style));
        w::background(frame, row, style);
    }
    let mut lines = vec![];
    match app.catalog {
        3 => {
            if let Some(name) = app.filtered_boards().get(app.catalog_selected) {
                let excluded =
                    hsk_sources::kanban::excluded(name, &app.config.sources.exclude_boards);
                lines.push(Line::styled(
                    t.clean(name),
                    t.text().add_modifier(Modifier::BOLD),
                ));
                catalog_fact(
                    &mut lines,
                    "status",
                    if excluded {
                        "excluded"
                    } else if hsk_sources::kanban::excluded(name, &app.config.sources.boards) {
                        "included"
                    } else {
                        "not included"
                    },
                    t,
                );
                lines.push(Line::default());
                lines.push(Line::styled(
                    if excluded {
                        "Excluded boards cannot be enabled."
                    } else {
                        "Space toggles this board and saves sources.boards."
                    },
                    t.dim(),
                ));
                lines.push(Line::styled(
                    "Cards are queried only for included, non-excluded boards.",
                    t.dim(),
                ));
            }
        }
        0 => {
            if let Some(r) = app
                .route_indices
                .get(app.catalog_selected)
                .map(|i| &app.routes[*i])
            {
                lines.push(Line::from(vec![
                    Span::styled(t.clean(&r.id), t.text().add_modifier(Modifier::BOLD)),
                    Span::raw(" "),
                    w::pill(badge(r.cost), t.badge(r.cost)),
                ]));
                lines.push(Line::default());
                for (label, value) in [
                    ("id", r.id.clone()),
                    ("group", r.group.clone()),
                    (
                        "context",
                        r.context_length
                            .map(|n| n.to_string())
                            .unwrap_or_else(|| "unknown".into()),
                    ),
                    ("base URL", r.base_url.clone()),
                    (
                        "pinned",
                        if app.config.sources.pinned_routes.contains(&r.id) {
                            "yes"
                        } else {
                            "no"
                        }
                        .into(),
                    ),
                ] {
                    catalog_fact(&mut lines, label, &value, t);
                }
                if r.group == "auto" {
                    lines.push(Line::styled(
                        "router alias: the serving model can change between turns",
                        t.state(ItemState::NeedsYou),
                    ));
                }
                let assigned = crate::config::RouteSetting::ALL
                    .into_iter()
                    .filter(|s| s.get(&app.config) == r.id)
                    .map(|s| s.name())
                    .collect::<Vec<_>>();
                catalog_fact(
                    &mut lines,
                    "assigned",
                    &if assigned.is_empty() {
                        "none".into()
                    } else {
                        assigned.join(", ")
                    },
                    t,
                );
                if let Some(prices) = app.pricing.get(&r.id).filter(|p| !p.is_empty()) {
                    lines.push(Line::default());
                    lines.push(Line::styled("Pricing (as advertised)", t.dim()));
                    for (name, value) in prices {
                        catalog_fact(&mut lines, name, value, t);
                    }
                }
                lines.push(Line::default());
                lines.push(Line::from(vec![
                    Span::styled("p ", t.accent()),
                    Span::styled("probe this route", t.dim()),
                ]));
                if let Some(p) = app.probes.get(&r.id) {
                    catalog_fact(
                        &mut lines,
                        "probe",
                        if p.error.is_some() { "error" } else { "ok" },
                        t,
                    );
                    if let Some(error) = &p.error {
                        lines.push(Line::styled(t.clean(error), t.state(ItemState::Failed)));
                    }
                    catalog_fact(&mut lines, "latency", &format!("{} ms", p.latency_ms), t);
                    catalog_fact(
                        &mut lines,
                        "served",
                        p.served_model.as_deref().unwrap_or("unknown"),
                        t,
                    );
                } else {
                    catalog_fact(&mut lines, "probe", "not probed", t);
                }
            }
        }
        1 => {
            if let Some(p) = app.filtered_profiles().get(app.catalog_selected) {
                lines.push(Line::styled(
                    t.clean(&p.name),
                    t.text().add_modifier(Modifier::BOLD),
                ));
                lines.push(Line::default());
                match app.profile_details.get(&p.name) {
                    Some(Ok(c)) => {
                        let (model, provider) = match &c.model {
                            Some(hsk_hermes::profile::ModelConfig::Name(n)) => {
                                (n.as_str(), "unspecified")
                            }
                            Some(hsk_hermes::profile::ModelConfig::Settings(s)) => (
                                s.default.as_deref().unwrap_or("unspecified"),
                                s.provider.as_deref().unwrap_or("unspecified"),
                            ),
                            None => ("unspecified", "unspecified"),
                        };
                        catalog_fact(&mut lines, "model", model, t);
                        catalog_fact(&mut lines, "provider", provider, t);
                        lines.push(Line::default());
                        lines.push(Line::styled("Fallback chain", t.dim()));
                        let fallbacks = c.fallback_providers.as_deref().unwrap_or(&[]);
                        if fallbacks.is_empty() {
                            lines.push(Line::styled("  none", t.text()));
                        }
                        for f in fallbacks {
                            lines
                                .push(Line::styled(if t.ascii { "  |" } else { "  ↓" }, t.faint()));
                            lines.push(Line::styled(
                                t.clean(&format!(
                                    "  {} / {}",
                                    f.provider.as_deref().unwrap_or("?"),
                                    f.model.as_deref().unwrap_or("?")
                                )),
                                t.text(),
                            ));
                        }
                        lines.push(Line::default());
                        catalog_fact(
                            &mut lines,
                            "max turns",
                            &c.agent
                                .as_ref()
                                .and_then(|a| a.max_turns)
                                .map(|n| n.to_string())
                                .unwrap_or_else(|| "unspecified".into()),
                            t,
                        );
                        let delegation = c.delegation.as_ref();
                        catalog_fact(
                            &mut lines,
                            "children",
                            &delegation
                                .and_then(|d| d.max_concurrent_children)
                                .map(|n| n.to_string())
                                .unwrap_or_else(|| "unspecified".into()),
                            t,
                        );
                        lines.push(Line::styled("Delegation routes", t.dim()));
                        if let Some(routes) = delegation
                            .and_then(|d| d.routes.as_ref())
                            .filter(|r| !r.is_empty())
                        {
                            for (name, route) in routes {
                                catalog_fact(
                                    &mut lines,
                                    name,
                                    &format!(
                                        "{} / {}",
                                        route.provider.as_deref().unwrap_or("?"),
                                        route.model.as_deref().unwrap_or("?")
                                    ),
                                    t,
                                );
                            }
                        } else {
                            lines.push(Line::styled("  none", t.text()));
                        }
                        catalog_fact(
                            &mut lines,
                            "memory",
                            c.memory
                                .as_ref()
                                .and_then(|m| m.provider.as_deref())
                                .unwrap_or("unspecified"),
                            t,
                        );
                    }
                    Some(Err(error)) => {
                        lines.push(Line::styled(t.clean(error), t.state(ItemState::Failed)))
                    }
                    None => lines.push(Line::styled("Profile details loading", t.dim())),
                }
                lines.push(Line::default());
                catalog_fact(&mut lines, "path", &p.path.display().to_string(), t);
            }
        }
        _ => {
            if let Some(s) = app.filtered_skills().get(app.catalog_selected) {
                lines.push(Line::styled(
                    t.clean(&s.name),
                    t.text().add_modifier(Modifier::BOLD),
                ));
                lines.push(Line::default());
                lines.push(Line::styled(t.clean(&s.description), t.text()));
                lines.push(Line::default());
                catalog_fact(&mut lines, "path", &s.path.display().to_string(), t);
            }
        }
    }
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), detail);
}
fn catalog_fact(lines: &mut Vec<Line<'static>>, label: &str, value: &str, t: &Theme) {
    lines.push(Line::from(vec![
        Span::styled(format!("{}  ", t.clean(label)), t.dim()),
        Span::styled(t.clean(value), t.text()),
    ]));
}
fn catalog_tabs(frame: &mut Frame<'_>, area: Rect, app: &App, map: &mut Map) {
    let t = &app.theme;
    let mut tabs = vec![];
    for (index, (label, count)) in [
        ("Routes", app.routes.len()),
        ("Profiles", app.profiles.len()),
        ("Skills", app.skills.len()),
        ("Boards", app.boards.len()),
    ]
    .into_iter()
    .enumerate()
    {
        if index > 0 {
            tabs.push(Span::styled(if t.ascii { " / " } else { " · " }, t.dim()));
        }
        let digits = count.to_string();
        let count = digits
            .chars()
            .enumerate()
            .map(|(i, c)| {
                if i > 0 && (digits.len() - i).is_multiple_of(3) {
                    format!(",{c}")
                } else {
                    c.to_string()
                }
            })
            .collect::<String>();
        let x = area.x + tabs.iter().map(Span::width).sum::<usize>() as u16;
        let rect = Rect::new(x, area.y + 2, (label.len() + count.len() + 1) as u16, 1);
        map.add(rect.intersection(area), Action::Catalog(index));
        tabs.push(Span::styled(
            format!("{label} {count}"),
            if app.catalog == index {
                t.tint(t.accent()).add_modifier(Modifier::BOLD)
            } else {
                t.dim()
            },
        ));
    }
    w::line(frame, area, 2, Line::from(tabs));
}
