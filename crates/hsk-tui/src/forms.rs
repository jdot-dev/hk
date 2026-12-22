//! Task form, context, per-task prompts and model defaults.
//! Narrow windows can expand the same preview that sits beside a wide form.
use crate::{
    app::{App, Field, badge},
    config::RouteSetting,
    controls::{button, inside, panel, row},
    dispatch::Target,
    input::TextView,
    pointer::{Action, Map},
    theme, widgets as w,
};
use crossterm::event::KeyCode;
use hsk_sources::ItemState;
use ratatui::{
    Frame,
    layout::Rect,
    style::Modifier,
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

fn section(field: Field) -> usize {
    match field {
        Field::Query | Field::Collection | Field::Snippets | Field::Skills => 1,
        Field::Prompt => 2,
        Field::Models => 3,
        _ => 0,
    }
}
const SECTIONS: [Field; 4] = [Field::Intent, Field::Query, Field::Prompt, Field::Models];

pub(crate) fn next_section(field: Field, back: bool) -> Field {
    SECTIONS[(section(field) + if back { SECTIONS.len() - 1 } else { 1 }) % SECTIONS.len()]
}

fn attachments(app: &App) -> usize {
    app.compose.hits.iter().filter(|h| h.checked).count() + app.compose.skills.len()
}

pub(crate) fn tabs(frame: &mut Frame<'_>, area: Rect, app: &App, map: &mut Map) {
    let c = &app.compose;
    let t = &app.theme;
    let n = attachments(app);
    let context = if n == 0 {
        "Context".into()
    } else {
        format!("Context {n}")
    };
    let prompt = match &c.draft {
        Some(d) => format!("Prompt {}/{}", c.node + 1, d.nodes.len()),
        None if !c.generated.is_empty() => "Prompt *".into(),
        None => "Prompt".into(),
    };
    let prompt = if area.width < 66 && prompt.len() + context.len() > 20 {
        "Prompt"
    } else {
        &prompt
    };
    let mut at = row(area, 2);
    let preview = if c.expanded {
        "F7 Back"
    } else if attachment(app).is_some() && !c.preview_open {
        "F7 Inspect"
    } else {
        "F7 Preview"
    };
    let right = at.right() - preview.len() as u16 - 2;
    button(
        frame,
        map,
        Rect::new(right, at.y, at.right() - right, 1),
        preview,
        Action::key(KeyCode::F(7)),
        if c.expanded {
            t.primary()
        } else {
            t.tint(t.accent())
        },
    );
    for (i, label) in ["Task", context.as_str(), prompt, "Models"]
        .iter()
        .enumerate()
    {
        let active = section(c.field) == i && !c.expanded;
        let style = if active {
            t.primary()
        } else {
            t.tint(t.text())
        };
        at.width = right.saturating_sub(at.x + 1);
        at.x += button(frame, map, at, label, Action::Section(SECTIONS[i]), style) + 1;
    }
    let space = right.saturating_sub(at.x);
    if space >= 8 {
        let label = if space >= 18 {
            "F6 next section"
        } else {
            "F6 next"
        };
        w::line(
            frame,
            Rect::new(at.x, at.y, space, 1),
            0,
            Line::styled(label, t.dim()),
        );
        map.add(
            Rect::new(at.x, at.y, label.len() as u16, 1),
            Action::key(KeyCode::F(6)),
        );
    }
}

fn cut(area: Rect, offset: u16, height: u16) -> Rect {
    Rect::new(
        area.x,
        area.y + offset.min(area.height),
        area.width,
        height.min(area.height.saturating_sub(offset)),
    )
}

fn pair(area: Rect, width: u16) -> (Rect, Rect) {
    let w = width.min(area.width.saturating_sub(1));
    (
        Rect { width: w, ..area },
        Rect::new(area.x + w + 1, area.y, area.width - w - 1, area.height),
    )
}

fn panes(body: Rect) -> (Rect, Option<Rect>) {
    let inner = w::inset(body);
    let form = cut(inner, 0, inner.height - 2);
    if body.width < theme::NARROW {
        return (form, None);
    }
    let (form, preview) = pair(form, theme::list_width(body.width) - 1);
    (form, Some(w::inset(preview)))
}

/// Keep the four selectors reachable even at 60x16. At larger sizes the
/// same controls get independent labels, outlines, and more room for text.
fn field_rect(area: Rect, field: Field) -> Rect {
    let h = area.height;
    let selectors = if h >= 12 { 3 } else { 1 };
    let work = if h >= 9 { 3 } else { 1 };
    let gap = u16::from(h >= 16);
    let extra = u16::from(h >= 20);
    let summary = if h >= 23 { 4 } else { 0 };
    let intent = h.saturating_sub(work + selectors * 2 + gap + extra * 2 + summary);
    match field {
        Field::Intent => cut(area, 0, intent),
        Field::Workdir => cut(area, intent + extra, work),
        Field::Target | Field::Route => {
            let (target, route) = pair(
                cut(area, intent + extra + work + gap, selectors),
                area.width * 2 / 5,
            );
            if field == Field::Target {
                target
            } else {
                route
            }
        }
        Field::Provider | Field::Judge => {
            let (provider, judge) = pair(
                cut(area, h - selectors - summary, selectors),
                area.width * 2 / 5,
            );
            if field == Field::Provider {
                provider
            } else {
                judge
            }
        }
        Field::Query | Field::Collection => {
            let (query, collection) = pair(cut(area, 0, 3), area.width * 3 / 5);
            if field == Field::Query {
                query
            } else {
                collection
            }
        }
        Field::Snippets | Field::Skills => {
            let (snippets, skills) = pair(cut(area, 5, h - 5), area.width * 11 / 20);
            if field == Field::Snippets {
                snippets
            } else {
                skills
            }
        }
        Field::Prompt => cut(area, 2, h - 2),
        Field::Models => area,
    }
}

fn text_rect(area: Rect, field: Field) -> Rect {
    let rect = field_rect(area, field);
    let mut value = inside(rect);
    if rect.height == 1 {
        value.x += 9;
        value.width = value.width.saturating_sub(9);
    }
    value
}

pub(crate) fn editor_area(app: &App) -> Rect {
    let (width, height) = app.viewport;
    if width < theme::MIN_WIDTH || height < theme::MIN_HEIGHT {
        return Rect::default();
    }
    text_rect(
        panes(Rect::new(0, 4, width, height - 6)).0,
        app.compose.field,
    )
}

fn textbox(frame: &mut Frame<'_>, area: Rect, app: &App, map: &mut Map, field: Field) {
    let c = &app.compose;
    let t = &app.theme;
    let rect = field_rect(area, field);
    let inner = text_rect(area, field);
    let focused = c.field == field;
    let editing = focused && app.editing;
    let value = c.value(field);
    let (title, placeholder) = match field {
        Field::Intent => ("Task intent / decision", "What should the swarm do?"),
        Field::Workdir => ("Working directory", "Path to the project"),
        Field::Query => ("Search notes", "Search for evidence"),
        Field::Collection => ("Collection", "Default collection"),
        _ => ("Prompt", "State the decision and name the evidence."),
    };
    let at = if editing { c.position() } else { 0 };
    let view = TextView::new(value, at, field, inner.width, inner.height, t.ascii);
    let hint = if editing && !c.selection().is_empty() {
        "Selected".to_string()
    } else if view.rows.len() > inner.height as usize {
        format!("{} / {}", view.line + 1, view.rows.len())
    } else if editing {
        "Editing".into()
    } else if focused {
        "Enter edit".into()
    } else {
        String::new()
    };
    if rect.height == 1 {
        frame
            .buffer_mut()
            .set_style(rect, if focused { t.tint(t.text()) } else { t.panel() });
        w::line(
            frame,
            rect,
            0,
            Line::styled(" Workdir ", if focused { t.accent() } else { t.dim() }),
        );
    } else {
        panel(frame, rect, title, &hint, focused, t);
    }
    map.add(rect, Action::Input(field, inner));
    if value.is_empty() {
        w::line(
            frame,
            inner,
            0,
            Line::styled(
                t.fit(placeholder, inner.width as usize),
                t.dim().add_modifier(Modifier::ITALIC),
            ),
        );
        if field == Field::Intent {
            w::line(
                frame,
                inner,
                1,
                Line::styled("Name the evidence. Write report.md", t.dim()),
            );
            w::line(
                frame,
                inner,
                2,
                Line::styled("Required sections: Evidence, Risks", t.dim()),
            );
        }
    } else {
        let selection = if editing { c.selection() } else { 0..0 };
        for (i, r) in view
            .rows
            .iter()
            .skip(view.first)
            .take(inner.height as usize)
            .enumerate()
        {
            let left = selection.start.clamp(r.start, r.end);
            let right = selection.end.clamp(r.start, r.end);
            w::line(
                frame,
                inner,
                i as u16,
                Line::from(vec![
                    Span::styled(t.clean(&value[r.start..left]), t.text()),
                    Span::styled(t.clean(&value[left..right]), t.primary()),
                    Span::styled(t.clean(&value[right..r.end]), t.text()),
                ]),
            );
        }
    }
    if editing && !app.help && app.confirmation.is_none() && !app.source_status {
        let x = inner.x + (view.column as u16).min(inner.width.saturating_sub(1));
        let y = inner.y + (view.line - view.first) as u16;
        frame.buffer_mut()[(x, y)].set_style(t.primary());
        frame.set_cursor_position((x, y));
    }
}

fn selector(frame: &mut Frame<'_>, area: Rect, app: &App, map: &mut Map, field: Field) {
    let c = &app.compose;
    let t = &app.theme;
    let focused = c.field == field;
    let rect = field_rect(area, field);
    let profile = app.profile_route();
    let (label, value, empty) = match field {
        Field::Target => (
            "Target",
            match &c.target {
                Target::Leaf => "Leaf worker",
                Target::Hermes { profile, .. } => profile,
            },
            "",
        ),
        Field::Route => (
            "Route",
            profile
                .as_ref()
                .map_or_else(|| app.task_route(), |r| r.model.as_str()),
            "Choose model",
        ),
        Field::Provider => (
            "Provider",
            c.provider.as_str(),
            if matches!(c.target, Target::Leaf) {
                "From route"
            } else {
                "Profile"
            },
        ),
        _ => ("Judge", app.config.judge_route.as_str(), "None"),
    };
    let mut content = inside(rect);
    if rect.height == 1 {
        frame
            .buffer_mut()
            .set_style(rect, if focused { t.tint(t.text()) } else { t.panel() });
        w::line(
            frame,
            rect,
            0,
            Line::styled(
                format!(" {label} "),
                if focused { t.accent() } else { t.dim() },
            ),
        );
        let offset = label.len() as u16 + 1;
        content.x += offset;
        content.width = content.width.saturating_sub(offset);
    } else {
        let hint = match field {
            Field::Route if profile.is_some() => "Profile default",
            Field::Route => match app.task_setting() {
                RouteSetting::Free => "Free tasks",
                RouteSetting::Local => "Local tasks",
                RouteSetting::Paid => "Paid tasks",
                _ => "",
            },
            Field::Judge if !value.is_empty() && focused => "Del clear",
            Field::Judge => "Optional",
            Field::Provider if !value.is_empty() => "Clear",
            _ => "",
        };
        panel(frame, rect, label, hint, focused, t);
    }
    let cost = (!value.is_empty()
        && (field == Field::Judge || (field == Field::Route && profile.is_none())))
    .then(|| app.cost(value));
    let suffix = if field == Field::Provider && !value.is_empty() {
        "x"
    } else {
        t.dropdown()
    };
    let available =
        usize::from(content.width).saturating_sub(2 + cost.map_or(0, |v| badge(v).len() + 2));
    let mut spans = vec![Span::styled(
        t.pad(
            if value.is_empty() { empty } else { value },
            available,
            false,
        ),
        if value.is_empty() { t.dim() } else { t.text() },
    )];
    if let Some(cost) = cost {
        spans.push(w::pill(badge(cost), t.badge(cost)));
    }
    spans.push(Span::styled(
        format!(" {suffix}"),
        if focused { t.accent() } else { t.dim() },
    ));
    w::line(frame, content, 0, Line::from(spans));
    map.add(rect, Action::Field(field));
}

fn task(frame: &mut Frame<'_>, area: Rect, app: &App, map: &mut Map) {
    textbox(frame, area, app, map, Field::Intent);
    textbox(frame, area, app, map, Field::Workdir);
    for field in [Field::Target, Field::Route, Field::Provider, Field::Judge] {
        selector(frame, area, app, map, field);
    }
    if area.height >= 23 {
        let c = &app.compose;
        let t = &app.theme;
        let rect = cut(area, area.height - 3, 3);
        let n = c.hits.iter().filter(|h| h.checked).count();
        let k = c.skills.len();
        let text = if n + k == 0 {
            "Add notes or skills".to_string()
        } else {
            format!(
                "{n} snippet{}   {k} skill{}",
                if n == 1 { "" } else { "s" },
                if k == 1 { "" } else { "s" }
            )
        };
        panel(frame, rect, "Context", "F6 open", false, t);
        w::line(frame, inside(rect), 0, Line::styled(text, t.text()));
        map.add(rect, Action::Section(Field::Query));
    }
}

fn checklist(frame: &mut Frame<'_>, area: Rect, app: &App, map: &mut Map, field: Field) {
    let t = &app.theme;
    let c = &app.compose;
    let mut rect = field_rect(area, field);
    rect.height -= excerpt_height(area);
    let focus = c.field == field;
    let snippets = field == Field::Snippets;
    let (title, len, count, empty) = if snippets {
        (
            "Snippets",
            c.hits.len(),
            c.hits.iter().filter(|h| h.checked).count(),
            "Retrieve notes above",
        )
    } else {
        (
            "Skills",
            app.skills.len(),
            c.skills.len(),
            "No skills available",
        )
    };
    let inner = inside(rect);
    let cap = inner.height as usize;
    let current = if focus {
        c.cursor.min(len.saturating_sub(1))
    } else {
        0
    };
    let start = (current + 1).saturating_sub(cap);
    let hint = if len > cap {
        format!("{} / {len}", current + 1)
    } else {
        format!("{count} selected")
    };
    panel(frame, rect, title, &hint, focus, t);
    map.add(rect, Action::Section(field));
    if len == 0 {
        w::line(
            frame,
            inner,
            0,
            Line::styled(t.fit(empty, inner.width as usize), t.dim()),
        );
    }
    for (y, index) in (start..len).take(cap).enumerate() {
        let (text, id, checked) = if snippets {
            let hit = &c.hits[index];
            (&hit.snippet.title, &hit.snippet.docid, hit.checked)
        } else {
            let name = &app.skills[index].name;
            (name, name, c.skills.contains(name))
        };
        let line = row(inner, y as u16);
        let selected = focus && current == index;
        let chip = w::chip(
            &t.fit(text, usize::from(inner.width.saturating_sub(5))),
            checked,
            selected,
            t,
        );
        if selected {
            frame.buffer_mut().set_style(line, t.primary());
        }
        w::line(
            frame,
            line,
            0,
            Line::from(if selected {
                chip.style(t.primary())
            } else {
                chip
            }),
        );
        map.add(line, Action::Check(field, index, id.clone(), false));
        map.add(
            Rect { width: 5, ..line },
            Action::Check(field, index, id.clone(), true),
        );
    }
}

fn context(frame: &mut Frame<'_>, area: Rect, app: &App, map: &mut Map) {
    let t = &app.theme;
    textbox(frame, area, app, map, Field::Query);
    textbox(frame, area, app, map, Field::Collection);
    button(
        frame,
        map,
        row(area, 3),
        "Retrieve ^R",
        Action::ctrl('r'),
        t.primary(),
    );
    let note = Rect::new(area.x + 15, area.y + 3, area.width - 15, 1);
    w::line(
        frame,
        note,
        0,
        Line::styled(
            t.fit("Only checked items will be attached", note.width as usize),
            t.dim(),
        ),
    );
    checklist(frame, area, app, map, Field::Snippets);
    checklist(frame, area, app, map, Field::Skills);
    let h = excerpt_height(area);
    if h > 0 {
        let r = cut(area, area.height - h, h);
        let (title, text) = attachment(app).unwrap_or((
            "Attachment details",
            "Select a name to inspect it. Click the checkbox or press Space to attach it.",
        ));
        panel(frame, r, &t.clean(title), "", false, t);
        description(frame, inside(r), text, t);
    }
}

fn excerpt_height(area: Rect) -> u16 {
    if area.height < 13 {
        0
    } else {
        (area.height / 4).clamp(4, 7)
    }
}

fn attachment(app: &App) -> Option<(&str, &str)> {
    let c = &app.compose;
    match c.field {
        Field::Snippets => c
            .hits
            .get(c.cursor)
            .map(|h| (h.snippet.title.as_str(), h.snippet.snippet.as_str())),
        Field::Skills => app
            .skills
            .get(c.cursor)
            .map(|s| (s.name.as_str(), s.description.as_str())),
        _ => None,
    }
}

fn description(frame: &mut Frame<'_>, area: Rect, text: &str, t: &theme::Theme) {
    use ratatui::widgets::{Paragraph, Wrap};
    frame.render_widget(
        Paragraph::new(t.clean(text))
            .wrap(Wrap { trim: false })
            .style(t.text()),
        area,
    );
}

fn prompt(frame: &mut Frame<'_>, area: Rect, app: &App, map: &mut Map) {
    let t = &app.theme;
    let c = &app.compose;
    if let Some(d) = &c.draft
        && let Some(node) = d.nodes.get(c.node)
    {
        let title = format!("Task {} / {}   {}", c.node + 1, d.nodes.len(), node.id);
        w::line(
            frame,
            area,
            0,
            Line::styled(t.fit(&title, (area.width - 19) as usize), t.accent()),
        );
        for (x, label, key, enabled) in [
            (17, "< Prev", KeyCode::Left, c.node > 0),
            (8, "Next >", KeyCode::Right, c.node + 1 < d.nodes.len()),
        ] {
            let r = Rect::new(area.right() - x, area.y, 8, 1);
            if enabled {
                button(frame, map, r, label, Action::Node(key), t.tint(t.accent()));
            } else {
                w::line(frame, r, 0, Line::styled(format!(" {label}"), t.faint()));
            }
        }
    } else {
        let label = if c.generated.trim().is_empty() {
            "The task intent is used until you add a prompt."
        } else {
            "This prompt will be sent in place of the intent."
        };
        w::line(
            frame,
            area,
            0,
            Line::styled(t.fit(label, area.width as usize), t.dim()),
        );
    }
    let text = c.value(Field::Prompt);
    let sections = hsk_plan::required_sections(text);
    let hint = if sections.is_empty() {
        "Markdown example  Required sections: Risks, Fixes".into()
    } else {
        format!("Required sections: {}", sections.join(", "))
    };
    w::line(
        frame,
        area,
        1,
        Line::styled(t.fit(&hint, area.width.into()), t.accent()),
    );
    if let Some(offset) = crate::input::sections_at(text) {
        map.add(row(area, 1), Action::Caret(Field::Prompt, offset));
    }
    textbox(frame, area, app, map, Field::Prompt);
}

fn actions(frame: &mut Frame<'_>, area: Rect, app: &App, map: &mut Map) {
    let t = &app.theme;
    if let Some((_, what)) = app.compose.busy {
        let time = app.now.saturating_sub(app.busy_at) / 1000;
        let label = format!("{}  {what}   {time}s", t.glyph(ItemState::Running, app.now));
        w::line(
            frame,
            area,
            0,
            Line::styled(label, t.state(ItemState::Running)),
        );
        if what != "launching" {
            button(
                frame,
                map,
                Rect::new(area.right() - 12, area.y, 12, 1),
                "Cancel Esc",
                Action::key(KeyCode::Esc),
                t.tint(t.accent()),
            );
        }
        return;
    }
    let mut bar = area;
    let gap = if area.width >= 70 { 2 } else { 1 };
    for (ch, label) in [('g', "Generate ^G"), ('d', "Plan DAG ^D"), ('p', "JSON ^P")] {
        let step = button(frame, map, bar, label, Action::ctrl(ch), t.tint(t.text())) + gap;
        bar.x += step;
        bar.width = bar.width.saturating_sub(step);
    }
    let review = if area.width >= 70 {
        "Review & run ^X"
    } else {
        "Review ^X"
    };
    let x = area.right() - review.width() as u16 - 2;
    if app.compose.draft.is_some() || !app.compose.generated.is_empty() {
        bar.width = x.saturating_sub(bar.x + 1);
        let label = if bar.width >= 15 {
            "F8 Use intent"
        } else {
            "F8"
        };
        button(
            frame,
            map,
            bar,
            label,
            Action::key(KeyCode::F(8)),
            t.tint(t.text()),
        );
    }
    button(
        frame,
        map,
        Rect::new(x, bar.y, area.right() - x, 1),
        review,
        Action::ctrl('x'),
        t.primary(),
    );
}

pub(crate) fn draw(frame: &mut Frame<'_>, body: Rect, app: &App, map: &mut Map) {
    let (form, preview) = panes(body);
    let t = &app.theme;
    let c = &app.compose;
    if !c.expanded {
        match section(c.field) {
            0 => task(frame, form, app, map),
            1 => context(frame, form, app, map),
            2 => prompt(frame, form, app, map),
            _ => models(frame, form, app, map),
        }
    }
    let preview = if c.expanded {
        Some(cut(w::inset(body), 0, form.height))
    } else {
        preview
    };
    if let Some(rect) = preview {
        frame.buffer_mut().set_style(rect, t.panel());
        map.preview = Some(rect);
        let inner = w::inset(rect);
        if c.expanded
            && !c.preview_open
            && let Some((title, text)) = attachment(app)
        {
            w::rule(frame, inner, 0, title, t);
            crate::render::preview_text(frame, cut(inner, 2, inner.height), text, app, map);
        } else {
            crate::render::preview(frame, inner, app, map);
        }
    }
    actions(frame, row(w::inset(body), body.height - 1), app, map);
}

fn picker_capacity(height: u16) -> usize {
    height.saturating_sub(10).clamp(1, 12) as usize
}

impl App {
    fn target_at(&self, index: usize) -> Target {
        match index.checked_sub(1).and_then(|i| self.profiles.get(i)) {
            Some(p) => Target::Hermes {
                profile: p.name.clone(),
                provider: None,
                model: None,
            },
            None => Target::Leaf,
        }
    }
    fn target_index(&self, target: &Target) -> Option<usize> {
        match target {
            Target::Leaf => Some(0),
            Target::Hermes { profile, .. } => self
                .profiles
                .iter()
                .position(|p| p.name == *profile)
                .map(|i| i + 1),
        }
    }

    pub(crate) fn pick_target(&mut self, target: Target) {
        if self.target_index(&target).is_none() {
            self.notice = "That profile is no longer available".into();
            return;
        }
        self.compose.picker = None;
        if target != self.compose.target {
            self.compose.target = target;
            self.compose.provider.clear();
            self.invalidate_preview();
        }
    }

    pub(crate) fn picker_key(&mut self, key: KeyCode) {
        let Some(target) = &self.compose.picker else {
            return;
        };
        match key {
            KeyCode::Esc => self.compose.picker = None,
            KeyCode::Enter => self.pick_target(target.clone()),
            code if crate::app::navigation(code) => {
                let current = self.target_index(target).unwrap_or_default();
                let index = crate::app::list_position(
                    code,
                    current,
                    self.profiles.len() + 1,
                    picker_capacity(self.viewport.1),
                );
                self.compose.picker = Some(self.target_at(index));
            }
            _ => {}
        }
    }
}

pub(crate) fn picker(frame: &mut Frame<'_>, app: &App, map: &mut Map) {
    let t = &app.theme;
    let Some(target) = &app.compose.picker else {
        return;
    };
    let screen = frame.area();
    let count = app.profiles.len() + 1;
    let cap = picker_capacity(screen.height).min(count);
    let current = app.target_index(target);
    let start = (current.unwrap_or(0) + 1).saturating_sub(cap);
    let width = (screen.width - 6).min(64);
    let height = cap as u16 + 6;
    let rect = Rect::new(
        (screen.width - width) / 2,
        (screen.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(ratatui::widgets::Clear, rect);
    panel(frame, rect, "Choose target", "Esc back", true, t);
    map.add(
        Rect::new(rect.right() - 11, rect.y, 10, 1),
        Action::key(KeyCode::Esc),
    );
    let area = inside(rect);
    let text = match current {
        None => "Profile unavailable. Select another target.",
        Some(0) if count == 1 => "No profiles available. Leaf tools stay in workdir.",
        Some(0) => "Leaf file tools stay inside the working directory.",
        _ => "HK does not enforce a sandbox on Hermes profiles.",
    };
    w::line(
        frame,
        area,
        0,
        Line::styled(t.fit(text, area.width as usize), t.dim()),
    );
    for (y, i) in (start..count).take(cap).enumerate() {
        let target = app.target_at(i);
        let name = match &target {
            Target::Leaf => "Leaf worker".to_owned(),
            Target::Hermes { profile, .. } => format!("Hermes / {profile}"),
        };
        let active = app.compose.target == target;
        let style = if current == Some(i) {
            t.primary()
        } else {
            t.page()
        };
        let line = row(area, y as u16 + 2);
        let text = format!(
            " {} {}",
            if active { "(*)" } else { "( )" },
            t.fit(&name, usize::from(line.width.saturating_sub(5)))
        );
        w::line(
            frame,
            line,
            0,
            Line::styled(t.pad(&text, line.width as usize, false), style),
        );
        map.add(line, Action::Target(target));
    }
    let pos = current.map_or_else(|| "-".into(), |i| (i + 1).to_string());
    w::line(
        frame,
        area,
        area.height - 1,
        Line::styled(
            format!("Up/Down   Enter choose     {pos} of {count}"),
            t.dim(),
        ),
    );
}

/// Keep the destination and disclosures visible while editing a long prompt.
pub(crate) fn settings(frame: &mut Frame<'_>, area: Rect, app: &App, map: &mut Map) {
    let c = &app.compose;
    let t = &app.theme;
    let target = match &c.target {
        Target::Leaf => "Leaf worker".to_owned(),
        Target::Hermes { profile, .. } => format!("Hermes / {profile}"),
    };
    let profile = app.profile_route();
    let route = profile
        .as_ref()
        .map_or_else(|| app.task_route(), |r| r.model.as_str());
    let destination = if profile.is_some() {
        format!("{route}   (profile)")
    } else if route.is_empty() {
        "Choose model".to_owned()
    } else {
        format!("{route}   ({})", badge(app.cost(route)))
    };
    let attached = match attachments(app) {
        0 => "Add notes or skills".into(),
        1 => "1 attachment".into(),
        n => format!("{n} attachments"),
    };
    let role = |setting: RouteSetting| {
        let id = setting.get(&app.config);
        if id.is_empty() {
            "Choose model".into()
        } else {
            format!("{id}   ({})", badge(app.cost(id)))
        }
    };
    let generate = role(RouteSetting::Prompt);
    let plan = role(RouteSetting::Plan);
    panel(frame, area, "Run settings", &target, false, t);
    let inner = inside(area);
    for (y, (label, value, action)) in [
        ("Project", c.workdir.as_str(), Action::Field(Field::Workdir)),
        ("Worker", &destination, Action::Field(Field::Route)),
        ("Generate", &generate, Action::Role(RouteSetting::Prompt)),
        ("Plan DAG", &plan, Action::Role(RouteSetting::Plan)),
        ("Context", &attached, Action::Section(Field::Query)),
    ]
    .into_iter()
    .enumerate()
    {
        let rect = row(inner, y as u16);
        w::line(
            frame,
            rect,
            0,
            Line::from(vec![
                Span::styled(t.pad(label, 10, false), t.dim()),
                Span::styled(
                    t.fit(value, usize::from(inner.width.saturating_sub(10))),
                    t.text(),
                ),
            ]),
        );
        map.add(rect, action);
    }
}

/// Saved defaults only. A Hermes profile uses its own model until explicitly overridden.
pub(crate) const ROLES: [(RouteSetting, &str, &str); 7] = [
    (RouteSetting::Leaf, "Worker", "Runs a single task"),
    (
        RouteSetting::Prompt,
        "Generate",
        "Turns the intent into a prompt",
    ),
    (
        RouteSetting::Plan,
        "Plan DAG",
        "Breaks the intent into tasks",
    ),
    (
        RouteSetting::Free,
        "Free tasks",
        "Runs plan tasks marked free",
    ),
    (
        RouteSetting::Local,
        "Local tasks",
        "Runs plan tasks marked local",
    ),
    (
        RouteSetting::Paid,
        "Paid tasks",
        "Runs plan tasks marked paid",
    ),
    (
        RouteSetting::Judge,
        "Judge",
        "Optional check of worker output",
    ),
];

fn models(frame: &mut Frame<'_>, area: Rect, app: &App, map: &mut Map) {
    let t = &app.theme;
    let c = &app.compose;
    let step = if area.height >= 23 {
        3
    } else if area.height >= 16 {
        2
    } else {
        1
    };
    let start = if area.height > 8 { 2 } else { 1 };
    let info = if app.profile_route().is_some() {
        "Saved defaults   Hermes uses its profile model"
    } else {
        "Saved defaults   Choose a role to change its model"
    };
    w::line(
        frame,
        area,
        0,
        Line::styled(t.fit(info, area.width as usize), t.dim()),
    );
    for (i, (setting, label, help)) in ROLES.iter().copied().enumerate() {
        let r = cut(area, start + i as u16 * step, step.min(2));
        let active = c.cursor == i;
        let base = if active { t.tint(t.text()) } else { t.panel() };
        frame.buffer_mut().set_style(r, base);
        let value = setting.get(&app.config);
        let cost = app.cost(value);
        let tag = if value.is_empty() { "" } else { badge(cost) };
        let empty = if setting == RouteSetting::Judge {
            "None"
        } else {
            "Choose model"
        };
        let room = usize::from(r.width).saturating_sub(21 + tag.len());
        let mut spans = vec![
            Span::styled(
                format!("{} ", t.rail(active)),
                if active { t.accent() } else { t.faint() },
            ),
            Span::styled(
                t.pad(label, 13, false),
                if active { t.accent() } else { t.text() }.add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                t.pad(if value.is_empty() { empty } else { value }, room, false),
                if value.is_empty() { t.dim() } else { t.text() },
            ),
        ];
        if !tag.is_empty() {
            spans.push(w::pill(tag, t.badge(cost)));
        } else {
            spans.push(Span::raw("  "));
        }
        spans.push(Span::styled(format!("  {}", t.dropdown()), t.accent()));
        w::line(frame, r, 0, Line::from(spans));
        if step > 1 {
            w::line(
                frame,
                r,
                1,
                Line::styled(
                    format!("  {}", t.fit(help, usize::from(r.width - 3))),
                    t.dim(),
                ),
            );
        }
        map.add(r, Action::Role(setting));
    }
}
