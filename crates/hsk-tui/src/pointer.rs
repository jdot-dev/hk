//! Targets come from the frame on screen. A click can select a row, but cannot
//! confirm a request or fall through an overlay to the screen underneath.
use crate::app::{App, Effect, Field, Msg, Screen};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};

#[derive(Clone, Debug)]
pub(crate) enum Action {
    Key(KeyEvent),
    Selected(KeyCode, String),
    Target(crate::dispatch::Target),
    Section(Field),
    Role(crate::config::RouteSetting),
    Field(Field),
    Input(Field, Rect),
    Caret(Field, usize),
    Check(Field, usize, String, bool),
    PlanNode(usize, String),
    Catalog(usize),
    Row(usize, String),
    Node(KeyCode),
    Scroll(bool),
}

impl Action {
    pub(crate) fn key(code: KeyCode) -> Self {
        Self::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }
    pub(crate) fn ctrl(ch: char) -> Self {
        Self::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL))
    }
}

#[derive(PartialEq)]
struct View {
    screen: Screen,
    dimensions: (u16, u16),
    catalog: usize,
    field: Field,
    expanded: bool,
    node: usize,
    modal: bool,
    picker: bool,
    filtering: bool,
}

impl View {
    fn of(app: &App) -> Self {
        Self {
            screen: app.screen,
            dimensions: app.viewport,
            catalog: app.catalog,
            field: app.compose.field,
            expanded: app.compose.expanded,
            node: app.compose.node,
            picker: app.compose.picker.is_some(),
            filtering: app.filtering,
            modal: app.help || app.source_status || app.confirmation.is_some(),
        }
    }
}

#[derive(Default)]
pub(crate) struct Map {
    view: Option<View>,
    hits: Vec<(Rect, Action)>,
    pub(crate) preview: Option<Rect>,
    pub(crate) scroll_limit: Option<u16>,
}

impl Map {
    pub(crate) fn begin(&mut self, app: &App) {
        self.hits.clear();
        self.preview = None;
        self.scroll_limit = None;
        self.view = Some(View::of(app));
    }
    pub(crate) fn add(&mut self, area: Rect, action: Action) {
        if !area.is_empty() {
            self.hits.push((area, action));
        }
    }
    pub(crate) fn event(&self, event: MouseEvent, app: &App) -> Option<Msg> {
        let view = self.view.as_ref()?;
        if *view != View::of(app) {
            return None;
        }
        let pos = Position::new(event.column, event.row);
        let action = match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let (_, hit) = self
                    .hits
                    .iter()
                    .rev()
                    .find(|(rect, _)| rect.contains(pos))?;
                match *hit {
                    Action::Input(field, rect) => {
                        let c = &app.compose;
                        let at = if app.editing && c.field == field {
                            c.position()
                        } else {
                            0
                        };
                        let view = crate::input::TextView::new(
                            c.value(field),
                            at,
                            field,
                            rect.width,
                            rect.height,
                            app.theme.ascii,
                        );
                        let row = pos
                            .y
                            .saturating_sub(rect.y)
                            .min(rect.height.saturating_sub(1));
                        let col = pos.x.saturating_sub(rect.x);
                        Action::Caret(field, view.offset(view.first + row as usize, col as usize))
                    }
                    _ => hit.clone(),
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let down = event.kind == MouseEventKind::ScrollDown;
                if !view.modal
                    && app.screen == Screen::Compose
                    && self.preview.is_some_and(|r| r.contains(pos))
                {
                    Action::Scroll(down)
                } else {
                    Action::key(if down { KeyCode::Down } else { KeyCode::Up })
                }
            }
            _ => return None,
        };
        Some(Msg::Click(action))
    }
}

impl App {
    pub(crate) fn selected_id(&self) -> Option<String> {
        match self.screen {
            Screen::Fleet => self.visible.get(self.selected).map(|i| i.key.clone()),
            Screen::Catalogs => self.catalog_key(self.catalog_selected),
            Screen::Runs => self.run_at(self.run_selected).map(|r| r.key.clone()),
            Screen::NeedsYou => {
                let view = self.needs_view();
                let rows = view.rows(self.now, self.attention.older_open);
                let index = self.needs_cursor(&view, &rows)?;
                view.row_key(rows[index]).map(str::to_owned)
            }
            Screen::Compose => None,
        }
    }

    pub(crate) fn click(&mut self, action: Action) -> Vec<Effect> {
        use KeyCode::*;
        let press = |app: &mut App, code| app.key(KeyEvent::new(code, KeyModifiers::NONE));
        if self.confirmation.is_some() || self.source_status || self.help {
            if let Action::Key(k) = action
                && (k.code == Esc || crate::app::navigation(k.code))
            {
                return self.key(k);
            }
            return vec![];
        }
        if self.compose.picker.is_some() {
            match action {
                Action::Target(target) => self.pick_target(target),
                Action::Key(key) => self.picker_key(key.code),
                _ => {}
            }
            return vec![];
        }
        match action {
            Action::Key(key) => {
                if self.filtering && key.code == Char('/') {
                    return vec![];
                }
                if matches!(key.code, Char('1'..='5' | '?' | 's')) {
                    self.editing = false;
                    self.filtering = false;
                }
                return self.key(key);
            }
            Action::Selected(code, id) if self.selected_id().as_ref() == Some(&id) => {
                self.filtering = false;
                return press(self, code);
            }
            Action::Catalog(i) if self.screen == Screen::Catalogs => {
                self.filtering = false;
                if i != self.catalog {
                    self.catalog = i;
                    self.catalog_selected = 0;
                    self.catalog_scroll = 0;
                }
            }
            Action::Row(index, key) => {
                self.filtering = false;
                match self.screen {
                    Screen::Fleet if self.visible.get(index).is_some_and(|i| i.key == key) => {
                        self.selected = index;
                        return self.selected_effect();
                    }
                    Screen::Runs if self.run_at(index).is_some_and(|r| r.key == key) => {
                        self.run_selected = index
                    }
                    Screen::Catalogs if self.catalog_key(index).as_ref() == Some(&key) => {
                        self.catalog_selected = index
                    }
                    Screen::NeedsYou => {
                        self.needs_key = Some(key);
                        self.selection_at = self.now;
                    }
                    _ => {}
                }
            }
            _ if self.screen != Screen::Compose || self.compose.busy.is_some() => {}
            Action::Scroll(down) => {
                let y = &mut self.compose.scroll;
                *y = if down {
                    y.saturating_add(3)
                } else {
                    y.saturating_sub(3)
                };
            }
            Action::Section(field) => self.focus_field(field, false),
            Action::Role(setting) => {
                if let Some(index) = crate::forms::ROLES
                    .iter()
                    .position(|(role, ..)| *role == setting)
                {
                    self.focus_field(Field::Models, false);
                    self.compose.cursor = index;
                    return press(self, Enter);
                }
            }
            Action::Caret(field, offset) => {
                self.focus_field(field, true);
                self.compose.caret = Some(offset);
            }
            Action::Field(field) => {
                self.focus_field(field, false);
                return press(self, Enter);
            }
            Action::PlanNode(index, id) => {
                if self
                    .compose
                    .draft
                    .as_ref()
                    .and_then(|d| d.nodes.get(index))
                    .is_some_and(|n| n.id == id)
                {
                    self.focus_field(Field::Prompt, false);
                    self.compose.node = index;
                    self.compose.scroll = 0;
                }
            }
            Action::Check(field, index, id, toggle) => {
                let same = match field {
                    Field::Snippets => self
                        .compose
                        .hits
                        .get(index)
                        .is_some_and(|h| h.snippet.docid == id),
                    Field::Skills => self.skills.get(index).is_some_and(|s| s.name == id),
                    _ => false,
                };
                if same {
                    self.focus_field(field, false);
                    self.compose.cursor = index;
                    if toggle {
                        return press(self, Char(' '));
                    }
                }
            }
            Action::Node(code) => {
                if !self.compose.expanded {
                    self.focus_field(Field::Prompt, false);
                }
                return press(self, code);
            }
            _ => {}
        }
        vec![]
    }
}
