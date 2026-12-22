//! The only home for palette, glyph and spacing decisions.
use crate::Error;
use hsk_sources::{ItemState, SourceKind, routes::Cost};
use ratatui::style::{Color, Modifier, Style};
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, path::Path};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(crate) const NAMES: [&str; 4] = ["ember", "tide", "paper", "neon"];
pub(crate) const PAD: u16 = 1;
pub(crate) const MIN_WIDTH: u16 = 60;
pub(crate) const MIN_HEIGHT: u16 = 16;
pub(crate) const NARROW: u16 = 100;
pub(crate) fn list_width(width: u16) -> u16 {
    (width * 48 / 100).max(52)
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Palette {
    pub accent: String,
    pub text: String,
    pub dim: String,
    pub faint: String,
    pub selected: String,
    pub running: String,
    pub needs_you: String,
    pub blocked: String,
    pub failed: String,
    pub waiting: String,
    pub done: String,
    pub free: String,
    pub local: String,
    pub paid: String,
    pub page: String,
}
pub(crate) fn builtins() -> Vec<Palette> {
    [
        include_str!("../themes/ember.toml"),
        include_str!("../themes/tide.toml"),
        include_str!("../themes/paper.toml"),
        include_str!("../themes/neon.toml"),
    ]
    .iter()
    .map(|s| {
        // These embedded files are validated by the theme tests before release.
        toml::from_str(s).expect("valid embedded palette")
    })
    .collect()
}
pub(crate) fn load(dir: &Path) -> Result<Vec<Palette>, Error> {
    fs::create_dir_all(dir)?;
    NAMES
        .iter()
        .zip(builtins())
        .map(|(name, default)| {
            let path = dir.join(format!("{name}.toml"));
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut f) => f.write_all(
                    toml::to_string_pretty(&default)
                        .map_err(|_| Error::Config)?
                        .as_bytes(),
                )?,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e.into()),
            }
            let p: Palette =
                toml::from_str(&fs::read_to_string(path)?).map_err(|_| Error::Config)?;
            for value in [
                &p.accent,
                &p.text,
                &p.dim,
                &p.faint,
                &p.selected,
                &p.running,
                &p.needs_you,
                &p.blocked,
                &p.failed,
                &p.waiting,
                &p.done,
                &p.free,
                &p.local,
                &p.paid,
                &p.page,
            ] {
                if rgb(value).is_none() {
                    return Err(Error::Config);
                }
            }
            Ok(p)
        })
        .collect()
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Depth {
    None,
    Ansi,
    Indexed,
    True,
}
impl Depth {
    pub(crate) fn detect(no_color: bool, colorterm: &str, term: &str) -> Self {
        if no_color {
            Self::None
        } else if matches!(colorterm, "truecolor" | "24bit") {
            Self::True
        } else if term.contains("256color") {
            Self::Indexed
        } else {
            Self::Ansi
        }
    }
}
pub(crate) fn rgb(s: &str) -> Option<(u8, u8, u8)> {
    if s.len() != 7 || !s.starts_with('#') || !s[1..].bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Some((
        u8::from_str_radix(&s[1..3], 16).ok()?,
        u8::from_str_radix(&s[3..5], 16).ok()?,
        u8::from_str_radix(&s[5..7], 16).ok()?,
    ))
}
pub(crate) fn indexed_rgb(i: u8) -> (u8, u8, u8) {
    const ANSI: [(u8, u8, u8); 16] = [
        (0, 0, 0),
        (128, 0, 0),
        (0, 128, 0),
        (128, 128, 0),
        (0, 0, 128),
        (128, 0, 128),
        (0, 128, 128),
        (192, 192, 192),
        (128, 128, 128),
        (255, 0, 0),
        (0, 255, 0),
        (255, 255, 0),
        (0, 0, 255),
        (255, 0, 255),
        (0, 255, 255),
        (255, 255, 255),
    ];
    if i < 16 {
        ANSI[i as usize]
    } else if i >= 232 {
        let c = 8 + 10 * (i - 232);
        (c, c, c)
    } else {
        let i = i - 16;
        let v = [0, 95, 135, 175, 215, 255];
        (
            v[(i / 36) as usize],
            v[((i / 6) % 6) as usize],
            v[(i % 6) as usize],
        )
    }
}
fn map(rgb: (u8, u8, u8), depth: Depth) -> Color {
    match depth {
        Depth::None => Color::Reset,
        Depth::True => Color::Rgb(rgb.0, rgb.1, rgb.2),
        Depth::Ansi | Depth::Indexed => {
            let range = if depth == Depth::Ansi { 0..16 } else { 16..256 };
            let i = range
                .min_by_key(|i| {
                    let c = indexed_rgb(*i as u8);
                    (i32::from(c.0) - i32::from(rgb.0)).pow(2)
                        + (i32::from(c.1) - i32::from(rgb.1)).pow(2)
                        + (i32::from(c.2) - i32::from(rgb.2)).pow(2)
                })
                .unwrap_or(0);
            if depth == Depth::Indexed {
                Color::Indexed(i as u8)
            } else {
                [
                    Color::Black,
                    Color::Red,
                    Color::Green,
                    Color::Yellow,
                    Color::Blue,
                    Color::Magenta,
                    Color::Cyan,
                    Color::Gray,
                    Color::DarkGray,
                    Color::LightRed,
                    Color::LightGreen,
                    Color::LightYellow,
                    Color::LightBlue,
                    Color::LightMagenta,
                    Color::LightCyan,
                    Color::White,
                ][i as usize]
            }
        }
    }
}
#[derive(Clone)]
pub(crate) struct Theme {
    pub palette: Palette,
    pub depth: Depth,
    pub ascii: bool,
    pub reduce_motion: bool,
}
impl Theme {
    pub(crate) fn new(config: &crate::Config) -> Self {
        Self {
            palette: Self::palette(config),
            depth: Depth::detect(
                config.runtime.no_color,
                &config.runtime.colorterm,
                &config.runtime.term,
            ),
            ascii: config.glyphs == "ascii",
            reduce_motion: config.reduce_motion,
        }
    }
    pub(crate) fn palette(config: &crate::Config) -> Palette {
        config
            .themes
            .get(&config.theme)
            .and_then(|s| toml::from_str(s).ok())
            .unwrap_or_else(|| {
                builtins().remove(NAMES.iter().position(|n| *n == config.theme).unwrap_or(0))
            })
    }
    pub(crate) fn color(&self, role: &str) -> Color {
        map(rgb(role).unwrap_or((128, 128, 128)), self.depth)
    }
    pub(crate) fn style(&self, role: &str) -> Style {
        if self.depth == Depth::None {
            Style::default()
        } else {
            Style::default().fg(self.color(role))
        }
    }
    pub(crate) fn text(&self) -> Style {
        self.style(&self.palette.text)
    }
    pub(crate) fn dim(&self) -> Style {
        self.style(&self.palette.dim)
    }
    pub(crate) fn faint(&self) -> Style {
        self.style(&self.palette.faint)
    }
    pub(crate) fn accent(&self) -> Style {
        self.style(&self.palette.accent)
    }
    pub(crate) fn state(&self, s: ItemState) -> Style {
        self.style(match s {
            ItemState::Running => &self.palette.running,
            ItemState::NeedsYou => &self.palette.needs_you,
            ItemState::Blocked => &self.palette.blocked,
            ItemState::Failed => &self.palette.failed,
            ItemState::Waiting => &self.palette.waiting,
            ItemState::Done | ItemState::Cancelled => &self.palette.done,
            ItemState::Idle => &self.palette.faint,
            ItemState::Unknown => &self.palette.dim,
        })
    }
    pub(crate) fn selected(&self, elapsed: u64) -> Style {
        self.surface(if self.reduce_motion {
            150
        } else {
            elapsed.min(150)
        })
    }
    fn surface(&self, n: u64) -> Style {
        if self.depth == Depth::None {
            return self.text();
        }
        let target = rgb(&self.palette.selected).unwrap_or((0, 0, 0));
        let base = rgb(&self.palette.page).unwrap_or((0, 0, 0));
        let blend = |a: u8, b: u8| ((u64::from(a) * (150 - n) + u64::from(b) * n) / 150) as u8;
        self.text().bg(map(
            (
                blend(base.0, target.0),
                blend(base.1, target.1),
                blend(base.2, target.2),
            ),
            self.depth,
        ))
    }
    pub(crate) fn page(&self) -> Style {
        self.surface(0)
    }
    pub(crate) fn panel(&self) -> Style {
        self.surface(75)
    }
    pub(crate) fn primary(&self) -> Style {
        let style = if self.depth == Depth::None {
            self.text().add_modifier(Modifier::REVERSED)
        } else {
            self.style(&self.palette.page)
                .bg(self.color(&self.palette.accent))
        };
        style.add_modifier(Modifier::BOLD)
    }
    pub(crate) fn corners(&self) -> [&'static str; 4] {
        if self.ascii {
            ["+"; 4]
        } else {
            ["╭", "╮", "╰", "╯"]
        }
    }
    pub(crate) fn dropdown(&self) -> &'static str {
        if self.ascii { "v" } else { "▾" }
    }
    pub(crate) fn badge(&self, c: Cost) -> Style {
        self.tint(self.style(match c {
            Cost::Free => &self.palette.free,
            Cost::Local => &self.palette.local,
            Cost::Paid => &self.palette.paid,
            Cost::Unknown => &self.palette.dim,
        }))
    }
    pub(crate) fn tint(&self, s: Style) -> Style {
        if self.depth == Depth::None {
            s
        } else {
            s.bg(self.color(&self.palette.selected))
        }
    }
    pub(crate) fn glyph(&self, s: ItemState, now: u64) -> &'static str {
        if self.ascii {
            match s {
                ItemState::Running => "*",
                ItemState::NeedsYou => "!",
                ItemState::Blocked => "#",
                ItemState::Failed => "x",
                ItemState::Waiting => "o",
                ItemState::Done => "+",
                ItemState::Cancelled => "-",
                ItemState::Idle => ".",
                ItemState::Unknown => "?",
            }
        } else {
            match s {
                ItemState::Running => ["◐", "◓", "◑", "◒"][if self.reduce_motion {
                    0
                } else {
                    (now / 250 % 4) as usize
                }],
                ItemState::NeedsYou => "▲",
                ItemState::Blocked => "◆",
                ItemState::Failed => "✗",
                ItemState::Waiting => "○",
                ItemState::Done => "✓",
                ItemState::Cancelled => "⊘",
                ItemState::Idle => "·",
                ItemState::Unknown => "?",
            }
        }
    }
    pub(crate) fn rail(&self, selected: bool) -> &'static str {
        if self.ascii {
            if selected { ">" } else { "|" }
        } else if selected {
            "▌"
        } else {
            "▏"
        }
    }
    pub(crate) fn rule(&self) -> &'static str {
        if self.ascii { "-" } else { "─" }
    }
    pub(crate) fn progress_fill(&self) -> &'static str {
        if self.ascii { "#" } else { "━" }
    }
    pub(crate) fn vertical(&self) -> &'static str {
        if self.ascii { "|" } else { "│" }
    }
    pub(crate) fn ellipsis(&self) -> &'static str {
        if self.ascii { "~" } else { "…" }
    }
    pub(crate) fn clean(&self, s: &str) -> String {
        s.chars()
            .filter(|c| !c.is_control() || *c == '\n')
            .map(|c| if self.ascii && !c.is_ascii() { '?' } else { c })
            .collect()
    }
    pub(crate) fn fit(&self, s: &str, width: usize) -> String {
        let s = self.clean(s).replace('\n', " ");
        if s.width() <= width {
            return s;
        }
        if width == 0 {
            return String::new();
        }
        let mut out = String::new();
        let mut used = 0;
        for c in s.chars() {
            let w = c.width().unwrap_or(0);
            if used + w > width - 1 {
                break;
            }
            out.push(c);
            used += w;
        }
        out.push_str(self.ellipsis());
        out
    }
    pub(crate) fn pad(&self, s: &str, width: usize, right: bool) -> String {
        let s = self.fit(s, width);
        let pad = " ".repeat(width.saturating_sub(s.width()));
        if right {
            format!("{pad}{s}")
        } else {
            format!("{s}{pad}")
        }
    }
}
pub(crate) fn tag(s: SourceKind) -> &'static str {
    match s {
        SourceKind::HskRun | SourceKind::HskTask => "hk",
        SourceKind::Tmux => "tm",
        SourceKind::Kanban => "kb",
        SourceKind::Codex => "cx",
        SourceKind::Claude => "cl",
        SourceKind::Hermes => "he",
        SourceKind::Omp => "op",
        SourceKind::OmhDag => "dg",
        SourceKind::Cron => "cr",
        SourceKind::LocalAi => "ai",
    }
}
pub(crate) fn source_name(s: SourceKind) -> &'static str {
    match s {
        SourceKind::HskRun => "hsk run",
        SourceKind::HskTask => "hsk task",
        SourceKind::Tmux => "tmux pane",
        SourceKind::Kanban => "kanban card",
        SourceKind::Codex => "codex session",
        SourceKind::Claude => "claude session",
        SourceKind::Hermes => "hermes session",
        SourceKind::Omp => "omp session",
        SourceKind::OmhDag => "omh dag",
        SourceKind::Cron => "cron job",
        SourceKind::LocalAi => "local model",
    }
}
pub(crate) fn state_name(s: ItemState) -> &'static str {
    match s {
        ItemState::NeedsYou => "needs you",
        ItemState::Running => "running",
        ItemState::Blocked => "blocked",
        ItemState::Failed => "failed",
        ItemState::Waiting => "waiting",
        ItemState::Done => "done",
        ItemState::Cancelled => "cancelled",
        ItemState::Idle => "idle",
        ItemState::Unknown => "unknown",
    }
}
pub(crate) fn age(ms: u64) -> String {
    let s = ms / 1000;
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else if s < 86400 {
        format!("{}h", s / 3600)
    } else {
        format!("{}d", s / 86400)
    }
}
impl Theme {
    pub(crate) fn pulse(&self, state: ItemState, now: u64) -> &'static str {
        if self.depth == Depth::None {
            self.glyph(state, now)
        } else if self.ascii {
            "|"
        } else {
            "▍"
        }
    }
    pub(crate) fn health(&self, state: ItemState) -> &'static str {
        if self.depth == Depth::None || self.ascii {
            self.glyph(state, 0)
        } else {
            "•"
        }
    }
    pub(crate) fn arrow(&self) -> &'static str {
        if self.ascii { ">" } else { "▶" }
    }
    pub(crate) fn trace_steps(&self) -> &'static str {
        if self.ascii {
            "_.-=*#"
        } else {
            "▁▂▃▄▅▆▇█"
        }
    }
    pub(crate) fn edge(&self, mask: u8) -> &'static str {
        if self.ascii {
            return match mask {
                1 | 4 | 5 => "|",
                2 | 8 | 10 => "-",
                _ => "+",
            };
        }
        match mask {
            1 | 4 | 5 => "│",
            2 | 8 | 10 => "─",
            6 => "╭",
            12 => "╮",
            3 => "╰",
            9 => "╯",
            14 => "┬",
            11 => "┴",
            7 => "├",
            13 => "┤",
            _ => "┼",
        }
    }
}
