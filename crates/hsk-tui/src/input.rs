//! One grapheme-aware layout for painting, pointing and moving the caret.
use crate::app::{App, Compose, Effect, Field, Screen};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

impl Field {
    pub(crate) fn multiline(self) -> bool {
        matches!(self, Field::Intent | Field::Prompt)
    }
}

impl Compose {
    /// The same editable text must drive the preview and the single-task spec.
    pub(crate) fn single_prompt(&self) -> &str {
        if self.generated.trim().is_empty() {
            &self.intent
        } else {
            &self.generated
        }
    }

    pub(crate) fn value(&self, field: Field) -> &str {
        match field {
            Field::Intent => &self.intent,
            Field::Workdir => &self.workdir,
            Field::Query => &self.query,
            Field::Collection => &self.collection,
            Field::Prompt => self
                .draft
                .as_ref()
                .and_then(|d| d.nodes.get(self.node))
                .map_or(&self.generated, |n| &n.prompt),
            _ => "",
        }
    }

    pub(crate) fn position(&self) -> usize {
        let value = self.value(self.field);
        self.caret
            .filter(|i| value.is_char_boundary(*i))
            .unwrap_or(value.len())
    }

    pub(crate) fn selection(&self) -> Range<usize> {
        let at = self.position();
        let start = self
            .anchor
            .filter(|i| self.value(self.field).is_char_boundary(*i))
            .unwrap_or(at);
        start.min(at)..start.max(at)
    }
}

/// Jump to the editable directive, even if a heading also occurs in the task description.
pub(crate) fn sections_at(text: &str) -> Option<usize> {
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if let Some((label, rest)) = line.split_once(':')
            && label.trim().eq_ignore_ascii_case("Required sections")
        {
            return Some(offset + line.len() - rest.trim_start().len());
        }
        offset += line.len();
    }
    None
}

fn cells(s: &str, ascii: bool) -> usize {
    if ascii { s.chars().count() } else { s.width() }
}

pub(crate) struct TextView<'a> {
    text: &'a str,
    ascii: bool,
    pub(crate) rows: Vec<Range<usize>>,
    pub(crate) line: usize,
    pub(crate) column: usize,
    pub(crate) first: usize,
}

impl<'a> TextView<'a> {
    /// Wrap losslessly, leaving the trailing cell available for a caret.
    pub(crate) fn new(
        text: &'a str,
        at: usize,
        field: Field,
        width: u16,
        height: u16,
        ascii: bool,
    ) -> Self {
        let width = usize::from(width.saturating_sub(1).max(1));
        let mut rows = Vec::new();
        let mut start = 0;
        let mut used = 0;
        if field.multiline() {
            for (i, g) in text.grapheme_indices(true) {
                if g.ends_with('\n') {
                    rows.push(start..i);
                    start = i + g.len();
                    used = 0;
                } else {
                    let n = cells(g, ascii);
                    if used + n > width && i > start {
                        rows.push(start..i);
                        start = i;
                        used = 0;
                    }
                    used += n;
                }
            }
        } else {
            // Keep the end of a long path in view while it is being edited.
            for (i, g) in text[..at].grapheme_indices(true).rev() {
                used += cells(g, ascii);
                if used > width {
                    start = i + g.len();
                    break;
                }
            }
        }
        rows.push(start..text.len());
        let line = rows.partition_point(|r| r.start <= at).saturating_sub(1);
        let column = cells(&text[rows[line].start..at], ascii);
        let first = (line + 1).saturating_sub(usize::from(height.max(1)));
        Self {
            text,
            ascii,
            rows,
            line,
            column,
            first,
        }
    }
    pub(crate) fn offset(&self, row: usize, column: usize) -> usize {
        let Some(range) = self.rows.get(row) else {
            return self.text.len();
        };
        let mut x = 0;
        for (i, g) in self.text[range.clone()].grapheme_indices(true) {
            x += cells(g, self.ascii);
            if x > column {
                return range.start + i;
            }
        }
        range.end
    }
}

fn pasted(value: &str, multiline: bool) -> String {
    value
        .replace("\r\n", "\n")
        .chars()
        .filter_map(|c| match c {
            '\r' | '\n' => Some(if multiline { '\n' } else { ' ' }),
            '\t' => Some(' '),
            _ if c.is_control() => None,
            _ => Some(c),
        })
        .collect()
}

impl App {
    pub(crate) fn focus_field(&mut self, field: Field, editing: bool) {
        let c = &mut self.compose;
        if c.field != field {
            c.cursor = 0;
            c.scroll = 0;
            if matches!(field, Field::Snippets | Field::Skills) {
                c.preview_open = false;
            }
        }
        c.field = field;
        c.anchor = None;
        c.caret = None;
        c.expanded = false;
        self.editing = editing && field.is_text();
    }

    /// Only a text destination can receive a paste. Never replay its contents as keys.
    pub(crate) fn paste(&mut self, text: &str) -> Vec<Effect> {
        if self.help
            || self.source_status
            || self.confirmation.is_some()
            || self.compose.picker.is_some()
        {
            return vec![];
        }
        if self.filtering {
            let query = match self.screen {
                Screen::Runs => &mut self.run_query,
                Screen::Catalogs => &mut self.catalog_query,
                Screen::Fleet => &mut self.filter,
                _ => return vec![],
            };
            query.push_str(&pasted(text, false));
            return self.filter_changed();
        }
        let c = &self.compose;
        if self.screen == Screen::Compose && c.busy.is_none() && !c.expanded && c.field.is_text() {
            let text = pasted(text, c.field.multiline());
            if !text.is_empty() {
                if !self.editing {
                    self.focus_field(c.field, true);
                }
                self.replace_text(self.compose.selection(), &text);
            }
        }
        vec![]
    }

    fn replace_text(&mut self, range: Range<usize>, text: &str) {
        let c = &mut self.compose;
        let value = match c.field {
            Field::Intent => &mut c.intent,
            Field::Workdir => &mut c.workdir,
            Field::Query => &mut c.query,
            Field::Collection => &mut c.collection,
            Field::Prompt => match &mut c.draft {
                Some(d) => match d.nodes.get_mut(c.node) {
                    Some(n) => &mut n.prompt,
                    None => return,
                },
                None => &mut c.generated,
            },
            _ => return,
        };
        let end = range.start + text.len();
        value.replace_range(range, text);
        c.caret = Some(end);
        c.anchor = None;
        self.invalidate_preview();
    }

    pub(crate) fn edit_text(&mut self, key: KeyEvent) {
        let c = &self.compose;
        let value = c.value(c.field);
        let at = c.position();
        let selection = c.selection();
        let prev = || {
            value[..at]
                .grapheme_indices(true)
                .next_back()
                .map_or(0, |(i, _)| i)
        };
        let next = || at + value[at..].graphemes(true).next().map_or(0, str::len);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let pos = match key.code {
            KeyCode::Tab | KeyCode::BackTab => {
                return self
                    .focus_field(c.field.next(shift || key.code == KeyCode::BackTab), false);
            }
            KeyCode::Char('a') if ctrl => {
                self.compose.anchor = Some(0);
                self.compose.caret = None;
                return;
            }
            KeyCode::Char('u') if ctrl => return self.replace_text(0..value.len(), ""),
            KeyCode::Char(ch)
                if !ctrl && !ch.is_control() && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                return self.replace_text(selection, &ch.to_string());
            }
            KeyCode::Enter if c.field.multiline() => return self.replace_text(selection, "\n"),
            KeyCode::Enter => return self.focus_field(c.field, false),
            KeyCode::Backspace | KeyCode::Delete if !selection.is_empty() => {
                return self.replace_text(selection, "");
            }
            KeyCode::Backspace => return self.replace_text(prev()..at, ""),
            KeyCode::Delete => return self.replace_text(at..next(), ""),
            KeyCode::Left if !shift && !selection.is_empty() => selection.start,
            KeyCode::Right if !shift && !selection.is_empty() => selection.end,
            KeyCode::Left => prev(),
            KeyCode::Right => next(),
            KeyCode::Home if ctrl || !c.field.multiline() => 0,
            KeyCode::End if ctrl || !c.field.multiline() => value.len(),
            KeyCode::Home | KeyCode::End | KeyCode::Up | KeyCode::Down => {
                let area = crate::forms::editor_area(self);
                let view = TextView::new(
                    value,
                    at,
                    c.field,
                    area.width,
                    area.height,
                    self.theme.ascii,
                );
                match key.code {
                    KeyCode::Home => view.rows[view.line].start,
                    KeyCode::End => view.rows[view.line].end,
                    KeyCode::Up => view.offset(view.line.saturating_sub(1), view.column),
                    _ => view.offset((view.line + 1).min(view.rows.len() - 1), view.column),
                }
            }
            _ => return,
        };
        self.compose.anchor = shift.then_some(c.anchor.unwrap_or(at));
        self.compose.caret = Some(pos);
    }
}
