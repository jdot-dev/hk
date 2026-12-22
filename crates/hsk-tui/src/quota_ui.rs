//! Codex quota gauge (footer) and advisory guard strip; display only, no launch is blocked here.
use crate::{app::App, theme::Theme, widgets as w};
use hsk_sources::{
    ItemState,
    quota::{self, FixedOffset, GuardLevel, QuotaStatus, Tone},
};
use ratatui::{
    Frame,
    layout::Rect,
    style::Style,
    text::{Line, Span},
};

/// The latest quota reading together with the zone its reset time is shown in.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Gauge {
    pub(crate) status: QuotaStatus,
    /// Seconds east of UTC for the reset time; injected so rendering never reads the clock.
    pub(crate) offset_secs: i32,
}
impl Gauge {
    /// A reading shown in the process's local time zone.
    pub(crate) fn live(status: QuotaStatus, now: u64) -> Self {
        let at = status
            .sample
            .as_ref()
            .and_then(|s| s.resets_at)
            .unwrap_or((now / 1000) as i64);
        Self {
            offset_secs: quota::local_offset(at).seconds(),
            status,
        }
    }
    /// A bare percentage with no window or reset time, for demo snapshots.
    pub(crate) fn percent(used_percent: f64) -> Self {
        Self {
            status: QuotaStatus {
                sample: Some(hsk_sources::quota::QuotaSample {
                    used_percent,
                    window_minutes: None,
                    resets_at: None,
                    plan_type: None,
                    recorded_ms: 0,
                    source_modified_ms: 0,
                }),
                reason: String::new(),
            },
            offset_secs: 0,
        }
    }
    fn offset(&self) -> FixedOffset {
        FixedOffset::from_seconds(self.offset_secs).unwrap_or(FixedOffset::UTC)
    }
}

fn tone_style(tone: Tone, t: &Theme) -> Style {
    match tone {
        Tone::Normal => t.dim(),
        Tone::NeedsYou => t.state(ItemState::NeedsYou),
        Tone::Failed => t.state(ItemState::Failed),
    }
}

/// Footer text and its theme role: `cx 42% · resets Tue 17:45`, shortened on narrow terminals.
pub(crate) fn footer(app: &App, narrow: bool) -> (String, Style) {
    let gauge = &app.quota;
    let text = if narrow {
        gauge.status.gauge_short()
    } else {
        gauge.status.gauge(app.now, gauge.offset())
    };
    (
        format!(" {}", app.theme.clean(&text)),
        tone_style(gauge.status.tone(app.now), &app.theme),
    )
}

/// The guard strip at or above `warn_percent`, with the failed role at `stop_percent`.
pub(crate) fn strip(app: &App) -> Option<(String, ItemState)> {
    let (level, text) =
        app.quota
            .status
            .strip(app.config.codex_guard, app.now, app.quota.offset())?;
    Some((
        text,
        if level == GuardLevel::Stop {
            ItemState::Failed
        } else {
            ItemState::NeedsYou
        },
    ))
}

/// Draw the strip on `row` of `area`; returns the number of rows used (0 or 1).
pub(crate) fn draw(frame: &mut Frame<'_>, area: Rect, row: u16, app: &App) -> u16 {
    let Some((text, state)) = strip(app) else {
        return 0;
    };
    if row >= area.height {
        return 0;
    }
    let t = &app.theme;
    let style = t.state(state);
    let glyph = t.glyph(state, 0);
    let text = t.fit(&text, usize::from(area.width).saturating_sub(3));
    w::line(
        frame,
        area,
        row,
        Line::from(vec![
            Span::styled(format!("{glyph} "), style),
            Span::styled(text, style),
        ]),
    );
    1
}

/// Draw the strip above a screen and return the area left for the screen itself.
pub(crate) fn above(frame: &mut Frame<'_>, area: Rect, app: &App) -> Rect {
    let used = draw(frame, area, 0, app);
    Rect::new(
        area.x,
        area.y + used,
        area.width,
        area.height.saturating_sub(used),
    )
}

/// Quota provenance, or the reason it is unknown, for the source status overlay.
pub(crate) fn summary(app: &App) -> String {
    app.quota.status.explain(app.now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, app::Screen, snapshot};
    use hsk_sources::quota::{CodexGuard, QuotaSample};

    /// 2023-11-14T22:13:20Z; the reset is Tuesday 17:45 at UTC-5.
    const NOW: u64 = 1_700_000_000_000;
    const RESET: i64 = 1_700_001_900;

    fn gauge(used: f64) -> Gauge {
        Gauge {
            status: QuotaStatus {
                sample: Some(QuotaSample {
                    used_percent: used,
                    window_minutes: Some(10_080),
                    resets_at: Some(RESET),
                    plan_type: None,
                    recorded_ms: NOW - 1000,
                    source_modified_ms: NOW - 1000,
                }),
                reason: String::new(),
            },
            offset_secs: -5 * 3600,
        }
    }
    fn app(used: Option<f64>) -> App {
        let mut app = App::new(
            Config::default(),
            std::path::PathBuf::from("/synthetic"),
            NOW,
        );
        app.viewport = (140, 30);
        app.theme.depth = crate::theme::Depth::detect(false, "truecolor", "xterm-256color");
        app.quota = used.map(gauge).unwrap_or_default();
        app
    }
    fn screen(app: &App) -> (String, ratatui::buffer::Buffer) {
        let buffer = snapshot::buffer(app, app.viewport.0, app.viewport.1).unwrap();
        let text = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        (text, buffer)
    }
    fn style_of(buffer: &ratatui::buffer::Buffer, text: &str, needle: &str) -> Style {
        let (y, line) = text
            .lines()
            .enumerate()
            .find(|(_, l)| l.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} not on screen:\n{text}"));
        let x = line[..line.find(needle).unwrap()].chars().count();
        // Wide glyphs do not occur left of the needles used here, so columns equal characters.
        buffer[(x as u16, y as u16)].style()
    }

    #[test]
    fn footer_shows_percent_and_local_reset_with_theme_roles_at_the_thresholds() {
        for (used, role) in [
            (42.0, None),
            (59.9, None),
            (60.0, Some(ItemState::NeedsYou)),
            (84.9, Some(ItemState::NeedsYou)),
            (85.0, Some(ItemState::Failed)),
        ] {
            let app = app(Some(used));
            let (text, style) = footer(&app, false);
            assert_eq!(
                text,
                format!(" cx {}% · resets Tue 17:45", used.floor() as u8)
            );
            let expected = role.map_or(app.theme.dim(), |r| app.theme.state(r));
            assert_eq!(style, expected, "{used}");
            let (rendered, buffer) = screen(&app);
            let last = rendered.lines().last().unwrap();
            assert!(last.contains(text.trim_start()), "{last}");
            assert_eq!(
                style_of(&buffer, &rendered, "cx ").fg,
                expected.fg,
                "{used}"
            );
        }
        // The needs-you and failed roles differ from the normal one in the default theme.
        let app = app(None);
        assert_ne!(app.theme.dim().fg, app.theme.state(ItemState::NeedsYou).fg);
        assert_ne!(
            app.theme.state(ItemState::NeedsYou).fg,
            app.theme.state(ItemState::Failed).fg
        );
    }

    #[test]
    fn footer_without_rate_limit_data_is_a_question_mark_and_the_overlay_says_why() {
        let mut app = app(None);
        app.quota.status =
            QuotaStatus::unknown("3 newest rollouts read (0 private), none has rate-limit data");
        assert_eq!(footer(&app, false).0, " cx ?");
        assert_eq!(footer(&app, false).1, app.theme.dim());
        assert!(strip(&app).is_none());
        app.source_status = true;
        let (rendered, _) = screen(&app);
        assert!(
            rendered.contains("quota unknown: 3 newest rollouts read"),
            "{rendered}"
        );
    }

    #[test]
    fn narrow_footer_drops_the_reset_time() {
        let mut app = app(Some(42.0));
        app.viewport = (80, 30);
        let (rendered, _) = screen(&app);
        let last = rendered.lines().last().unwrap();
        assert!(
            last.contains("cx 42%") && !last.contains("resets"),
            "{last}"
        );
    }

    #[test]
    fn strip_appears_at_warn_and_turns_failed_at_stop_on_fleet_and_needs_you() {
        for (used, expected) in [
            (69.9, None),
            (70.0, Some(ItemState::NeedsYou)),
            (72.0, Some(ItemState::NeedsYou)),
            (89.9, Some(ItemState::NeedsYou)),
            (90.0, Some(ItemState::Failed)),
            (97.0, Some(ItemState::Failed)),
        ] {
            for start in [Screen::Fleet, Screen::NeedsYou] {
                let mut app = app(Some(used));
                app.screen = start;
                assert_eq!(strip(&app).map(|s| s.1), expected, "{used}");
                let (rendered, buffer) = screen(&app);
                let line = format!(
                    "Codex weekly quota {}%, resets Tue 17:45",
                    used.floor() as u8
                );
                assert_eq!(
                    rendered.contains(&line),
                    expected.is_some(),
                    "{used}\n{rendered}"
                );
                if let Some(state) = expected {
                    assert_eq!(
                        style_of(&buffer, &rendered, "Codex weekly quota").fg,
                        app.theme.state(state).fg,
                        "{used}"
                    );
                    // Fleet: directly under the list rule, above the first group heading.
                    // Needs you: the first row of the screen.
                    let row = rendered
                        .lines()
                        .position(|l| l.contains("Codex weekly quota"))
                        .unwrap();
                    assert_eq!(
                        row,
                        if start == Screen::Fleet { 5 } else { 4 },
                        "{rendered}"
                    );
                }
            }
        }
    }

    #[test]
    fn strip_follows_configured_thresholds_and_ignores_an_expired_window() {
        let mut app = app(Some(55.0));
        assert!(strip(&app).is_none());
        app.config.codex_guard = CodexGuard {
            warn_percent: 50,
            stop_percent: 55,
        };
        assert_eq!(strip(&app).map(|s| s.1), Some(ItemState::Failed));
        app.now = RESET as u64 * 1000;
        assert!(strip(&app).is_none());
        assert_eq!(footer(&app, false).0, " cx 55% · stale, reset Tue 17:45");
        assert_eq!(footer(&app, false).1, app.theme.dim());
    }

    #[test]
    fn guard_section_loads_from_config_with_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[codex_guard]\nstop_percent = 80\n").unwrap();
        let config = Config::load_with_env_default(&path, None).unwrap();
        assert_eq!(
            config.codex_guard,
            CodexGuard {
                warn_percent: 70,
                stop_percent: 80
            }
        );
        assert_eq!(Config::default().codex_guard, CodexGuard::default());
        let written = toml::to_string_pretty(&Config::default()).unwrap();
        assert!(
            written.contains("[codex_guard]\nwarn_percent = 70\nstop_percent = 90"),
            "{written}"
        );
    }
}
