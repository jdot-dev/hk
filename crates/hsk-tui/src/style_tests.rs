use crate::{
    Config,
    app::*,
    graph::{self, Node},
    snapshot,
    theme::{self, Depth, Theme},
    widgets::{self, Strip},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hsk_sources::{FleetItem, ItemState, SourceKind, SourceSnapshot};
use ratatui::{
    Terminal,
    backend::TestBackend,
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier},
    text::Line,
};
use std::{collections::BTreeSet, fs, path::PathBuf};
use unicode_width::UnicodeWidthStr;
const STATES: [ItemState; 9] = [
    ItemState::Running,
    ItemState::NeedsYou,
    ItemState::Blocked,
    ItemState::Failed,
    ItemState::Waiting,
    ItemState::Done,
    ItemState::Cancelled,
    ItemState::Idle,
    ItemState::Unknown,
];
fn theme(name: &str) -> Theme {
    let mut t = Theme::new(&Config {
        theme: name.into(),
        ..Default::default()
    });
    t.depth = Depth::True;
    t
}
fn item(state: ItemState, title: &str) -> FleetItem {
    FleetItem {
        key: title.into(),
        source: SourceKind::HskTask,
        title: title.into(),
        state,
        detail: "mock".into(),
        updated_ms: 1000,
        attention: None,
        open_hint: None,
        model_evidence: None,
        parent: None,
        origin: Default::default(),
    }
}
fn strips(t: &Theme, selected: bool) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(80, 9)).unwrap();
    terminal
        .draw(|f| {
            for (y, state) in STATES.into_iter().enumerate() {
                let item = item(state, "Build typed events");
                widgets::strip(
                    f,
                    Rect::new(0, y as u16, 80, 1),
                    Strip {
                        item: &item,
                        selected,
                        stale: false,
                        times: &[],
                        now: 121000,
                        elapsed: 150,
                    },
                    t,
                );
            }
        })
        .unwrap();
    terminal.backend().buffer().clone()
}
fn text(b: &Buffer) -> String {
    (0..b.area.height)
        .map(|y| {
            let mut s = String::new();
            let mut skip = 0;
            for x in 0..b.area.width {
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                let c = b[(x, y)].symbol();
                s.push_str(c);
                skip = c.width().saturating_sub(1);
            }
            s
        })
        .collect::<Vec<_>>()
        .join("\n")
}
fn key(app: &mut App, key: KeyCode) {
    app.update(Msg::Key(KeyEvent::new(key, KeyModifiers::NONE)));
}
#[test]
fn rails_glyphs_and_state_colours_in_every_theme() {
    for name in theme::NAMES {
        let t = theme(name);
        let b = strips(&t, false);
        for (y, state) in STATES.into_iter().enumerate() {
            assert_eq!(b[(0, y as u16)].symbol(), "▏");
            assert_eq!(b[(1, y as u16)].symbol(), t.glyph(state, 121000));
            assert_eq!(b[(0, y as u16)].fg, t.state(state).fg.unwrap());
            assert_eq!(b[(1, y as u16)].fg, t.state(state).fg.unwrap());
            assert_eq!(b[(79, y as u16)].bg, Color::Reset);
        }
    }
}
#[test]
fn selected_strip_paints_every_cell_and_only_title_is_bold() {
    for name in theme::NAMES {
        let t = theme(name);
        let b = strips(&t, true);
        for y in 0..9 {
            for x in 0..80 {
                assert_eq!(b[(x, y)].bg, t.color(&t.palette.selected), "{name} {x},{y}");
            }
            assert_eq!(b[(0, y)].symbol(), "▌");
            assert_eq!(b[(0, y)].fg, t.color(&t.palette.accent));
            assert!(b[(7, y)].modifier.contains(Modifier::BOLD));
            assert!(!b[(1, y)].modifier.contains(Modifier::BOLD));
        }
    }
}
#[test]
fn group_heading_has_dim_label_and_faint_rule_with_gap() {
    let t = theme("ember");
    let mut terminal = Terminal::new(TestBackend::new(40, 1)).unwrap();
    terminal
        .draw(|f| widgets::heading(f, f.area(), 0, "needs you", 2, None, &t))
        .unwrap();
    let b = terminal.backend().buffer();
    assert!(text(b).starts_with("NEEDS YOU  2  ─"));
    assert_eq!(b[(0, 0)].fg, t.color(&t.palette.dim));
    assert_eq!(b[(14, 0)].fg, t.color(&t.palette.faint));
}
#[test]
fn pulse_matches_attention_order_and_state_colours() {
    let mut app = snapshot::demo(Config::default());
    app.theme = theme("tide");
    let b = snapshot::buffer(&app, 120, 36).unwrap();
    for (x, item) in app.visible.iter().enumerate() {
        assert_eq!(
            b[(x as u16 + 1, 2)].fg,
            app.theme.state(item.state).fg.unwrap()
        );
        assert_eq!(b[(x as u16 + 1, 2)].symbol(), "▍");
    }
    assert!(app.visible[..3].iter().all(|i| i.attention.is_some()));
}
#[test]
fn activity_bins_scale_and_flatline_is_faint() {
    let t = theme("ember");
    let now = 400000;
    let times = vec![
        now - 280000,
        now - 240000,
        now - 240001,
        now,
        now - 1,
        now - 2,
        now - 3,
    ];
    let (trace, flat) = widgets::trace(&times, now, &t);
    assert_eq!(trace.chars().count(), 8);
    assert_eq!(trace.chars().last(), Some('█'));
    assert!(!flat);
    assert_eq!(
        widgets::trace(&[now - 300000], now, &t),
        ("▁".repeat(8), true)
    );
    let mut terminal = Terminal::new(TestBackend::new(80, 1)).unwrap();
    terminal
        .draw(|f| {
            widgets::strip(
                f,
                f.area(),
                Strip {
                    item: &item(ItemState::Running, "Quiet worker"),
                    selected: false,
                    stale: false,
                    times: &[now - 300000],
                    now,
                    elapsed: 150,
                },
                &t,
            )
        })
        .unwrap();
    let b = terminal.backend().buffer();
    let x = (0..80).find(|x| b[(*x, 0)].symbol() == "▁").unwrap();
    assert_eq!(b[(x, 0)].fg, t.color(&t.palette.faint));
    let doubled = times
        .iter()
        .chain(times.iter())
        .copied()
        .collect::<Vec<_>>();
    assert_eq!(widgets::trace(&doubled, now, &t).0, trace);
}
#[test]
fn no_color_clears_attributes_and_preserves_distinct_states() {
    let mut t = theme("paper");
    t.depth = Depth::detect(true, "truecolor", "xterm-256color");
    let b = strips(&t, true);
    let mut glyphs = BTreeSet::new();
    for y in 0..9 {
        glyphs.insert(b[(1, y)].symbol().to_owned());
    }
    assert_eq!(glyphs.len(), 9);
    for c in &b.content {
        assert_eq!(c.fg, Color::Reset);
        assert_eq!(c.bg, Color::Reset);
    }
    let mut app = snapshot::demo(Config::default());
    app.theme = t;
    for screen in [
        Screen::Fleet,
        Screen::Compose,
        Screen::Catalogs,
        Screen::Runs,
    ] {
        app.screen = screen;
        for c in &snapshot::buffer(&app, 120, 36).unwrap().content {
            assert_eq!(c.fg, Color::Reset);
            assert_eq!(c.bg, Color::Reset);
        }
    }
}
#[test]
fn ascii_is_ascii_on_all_screens_and_modals() {
    let mut app = snapshot::demo(Config {
        glyphs: "ascii".into(),
        ..Default::default()
    });
    app.compose.intent = "型の整理 <script> & 'quote'".into();
    for screen in [
        Screen::Fleet,
        Screen::Compose,
        Screen::Catalogs,
        Screen::Runs,
    ] {
        app.screen = screen;
        for help in [false, true] {
            app.help = help;
            let b = snapshot::buffer(&app, 120, 36).unwrap();
            assert!(
                b.content.iter().all(|c| c.symbol().is_ascii()),
                "{}",
                text(&b)
            );
        }
    }
    app.help = false;
    app.confirmation = Some(Confirmation {
        text: "Confirm 型?".into(),
        typed: String::new(),
        needs_yes: true,
        action: ConfirmAction::Cancel(PathBuf::from("/fixture")),
    });
    assert!(text(&snapshot::buffer(&app, 80, 24).unwrap()).is_ascii());
}
#[test]
fn indexed_and_ansi_mapping_and_detection() {
    assert_eq!(Depth::detect(false, "24bit", ""), Depth::True);
    assert_eq!(Depth::detect(false, "", "xterm-256color"), Depth::Indexed);
    assert_eq!(Depth::detect(false, "", "vt100"), Depth::Ansi);
    let mut t = theme("ember");
    t.depth = Depth::Indexed;
    assert_eq!(t.color("#FF0000"), Color::Indexed(196));
    assert_eq!(t.color("#808080"), Color::Indexed(244));
    let b = strips(&t, false);
    assert!(matches!(b[(1, 0)].fg, Color::Indexed(_)));
    t.depth = Depth::Ansi;
    assert_eq!(t.color("#FF0000"), Color::LightRed);
    assert_eq!(t.color("#008000"), Color::Green);
    assert_eq!(t.color("#000080"), Color::Blue);
    assert!(!matches!(
        strips(&t, false)[(1, 0)].fg,
        Color::Rgb(..) | Color::Indexed(_)
    ));
}
#[test]
fn wide_titles_preserve_age_and_detail_columns_and_one_ellipsis() {
    let t = theme("ember");
    let mut terminal = Terminal::new(TestBackend::new(80, 2)).unwrap();
    terminal
        .draw(|f| {
            for (y, title) in [
                "A very long normal title ".repeat(5),
                "型の整理と検証 ".repeat(12),
            ]
            .iter()
            .enumerate()
            {
                widgets::strip(
                    f,
                    Rect::new(0, y as u16, 80, 1),
                    Strip {
                        item: &item(ItemState::Running, title),
                        selected: false,
                        stale: false,
                        times: &[],
                        now: 121000,
                        elapsed: 150,
                    },
                    &t,
                );
            }
        })
        .unwrap();
    let b = terminal.backend().buffer();
    for x in 62..80 {
        assert_eq!(b[(x, 0)].symbol(), b[(x, 1)].symbol());
    }
    for line in text(b).lines() {
        assert_eq!(line.width(), 80);
        assert_eq!(line.matches('…').count(), 1);
        assert!(line.ends_with("  2m"));
    }
}
#[test]
fn responsive_split_and_minimum_size() {
    let mut app = snapshot::demo(Config::default());
    app.theme = theme("ember");
    let wide = snapshot::buffer(&app, 120, 36).unwrap();
    assert_eq!(wide[(57, 4)].symbol(), "│");
    let narrow = snapshot::buffer(&app, 80, 24).unwrap();
    assert_ne!(narrow[(32, 4)].symbol(), "│");
    assert!(
        text(&narrow)
            .lines()
            .skip(14)
            .any(|s| s.contains("Research brief"))
    );
    for (w, h) in [(59, 24), (120, 15)] {
        assert!(
            text(&snapshot::buffer(&app, w, h).unwrap())
                .contains("Please enlarge to at least 60 x 16")
        );
    }
    for screen in [
        Screen::Fleet,
        Screen::Compose,
        Screen::Catalogs,
        Screen::Runs,
    ] {
        app.screen = screen;
        for (w, h) in [(1, 1), (60, 16), (80, 24), (99, 16), (100, 36)] {
            let b = snapshot::buffer(&app, w, h).unwrap();
            for row in text(&b).lines() {
                assert_eq!(row.width(), w as usize);
            }
        }
    }
}
#[test]
fn theme_files_first_run_edits_and_f2_cycle() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("tui.toml");
    Config::load_with_env_default(&path, None).unwrap();
    for name in theme::NAMES {
        assert!(temp.path().join(format!("themes/{name}.toml")).is_file());
    }
    let palette = temp.path().join("themes/tide.toml");
    fs::write(
        &palette,
        fs::read_to_string(&palette)
            .unwrap()
            .replace("#4FB6B0", "#123456"),
    )
    .unwrap();
    let config = Config::load_with_env_default(&path, None).unwrap();
    let mut app = App::new(config, temp.path().into(), 1000);
    app.theme.depth = Depth::True;
    assert_eq!(app.config.theme, "neon");
    key(&mut app, KeyCode::F(2));
    assert_eq!(app.config.theme, "ember");
    key(&mut app, KeyCode::F(2));
    assert_eq!(app.config.theme, "tide");
    assert_eq!(
        snapshot::buffer(&app, 120, 36).unwrap()[(1, 0)].fg,
        Color::Rgb(0x12, 0x34, 0x56)
    );
    key(&mut app, KeyCode::F(2));
    assert_eq!(app.config.theme, "paper");
    key(&mut app, KeyCode::F(2));
    assert_eq!(app.config.theme, "neon");
    assert_eq!(app.theme.palette.accent, "#CBA6F7");
    assert!(fs::read_to_string(palette).unwrap().contains("#123456"));
}
#[test]
fn toast_timing_and_errors_use_injected_clock() {
    struct Clock(u64);
    impl crate::runtime::Clock for Clock {
        fn now(&self) -> u64 {
            self.0
        }
    }
    use crate::runtime::Clock as _;
    let clock = Clock(1000);
    let mut app = App::new(Config::default(), "/fixture".into(), clock.now());
    app.theme = theme("ember");
    app.update(Msg::Notice("Saved".into()));
    app.update(Msg::Tick(2999));
    assert_eq!(app.notice, "Saved");
    app.update(Msg::Tick(3000));
    assert!(app.notice.is_empty());
    app.update(Msg::ErrorNotice("Dispatch failed".into()));
    app.update(Msg::Tick(9000));
    let b = snapshot::buffer(&app, 120, 36).unwrap();
    assert!(text(&b).contains("Dispatch failed"));
    assert_eq!(
        b[(1, 34)].fg,
        app.theme.state(ItemState::Failed).fg.unwrap()
    );
    key(&mut app, KeyCode::F(2));
    assert_eq!(app.notice, "Dispatch failed");
    assert!(app.notice_error);
    key(&mut app, KeyCode::Esc);
    assert!(app.notice.is_empty());
}
fn nodes(deps: &[(&str, &[&str])]) -> Vec<Node> {
    deps.iter()
        .map(|(id, deps)| Node {
            id: (*id).into(),
            depends: deps.iter().map(|s| (*s).into()).collect(),
            state: ItemState::Waiting,
        })
        .collect()
}
fn assert_routes_avoid_labels(g: &graph::Graph) {
    for edge in &g.edges {
        for pair in edge.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            for y in a.1.min(b.1)..=a.1.max(b.1) {
                for x in a.0.min(b.0)..=a.0.max(b.0) {
                    assert!(
                        !g.nodes
                            .iter()
                            .any(|n| y == n.y && x >= n.x && x < n.x + n.width),
                        "edge {x},{y} crosses node"
                    );
                }
            }
        }
    }
}
#[test]
fn graph_chain() {
    let g = graph::layout(&nodes(&[("a", &[]), ("b", &["a"]), ("c", &["b"])]));
    assert_eq!(
        g.nodes.iter().map(|n| n.depth).collect::<Vec<_>>(),
        [0, 1, 2]
    );
    assert_eq!(g.edges.len(), 2);
    assert_routes_avoid_labels(&g);
}
#[test]
fn graph_diamond() {
    let g = graph::layout(&nodes(&[
        ("a", &[]),
        ("b", &["a"]),
        ("c", &["a"]),
        ("d", &["b", "c"]),
    ]));
    assert_eq!(g.nodes[1].x, g.nodes[2].x);
    assert_ne!(g.nodes[1].y, g.nodes[2].y);
    assert_eq!(g.edges.len(), 4);
    assert_routes_avoid_labels(&g);
}
#[test]
fn graph_fanout_six() {
    let mut ns = nodes(&[("root", &[])]);
    ns.extend((0..6).map(|i| Node {
        id: format!("n{i}"),
        depends: vec!["root".into()],
        state: ItemState::Waiting,
    }));
    let g = graph::layout(&ns);
    assert_eq!(g.height, 11);
    assert_eq!(g.edges.len(), 6);
    assert_routes_avoid_labels(&g);
}
#[test]
fn graph_disconnected_components() {
    let g = graph::layout(&nodes(&[
        ("a", &[]),
        ("b", &["a"]),
        ("c", &[]),
        ("d", &["c"]),
    ]));
    assert_eq!(g.nodes[0].depth, 0);
    assert_eq!(g.nodes[2].depth, 0);
    assert_ne!(g.nodes[0].y, g.nodes[2].y);
    assert_eq!(g.edges.len(), 2);
    assert_routes_avoid_labels(&g);
}
#[test]
fn graph_thirty_nodes_table() {
    let ns = (0..30)
        .map(|i| Node {
            id: format!("n{i}"),
            depends: if i == 0 {
                vec![]
            } else {
                vec![format!("n{}", i - 1)]
            },
            state: ItemState::Waiting,
        })
        .collect::<Vec<_>>();
    let g = graph::layout(&ns);
    assert!(g.table);
    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    term.draw(|f| graph::draw(f, f.area(), &ns, &theme("ember"), 0, 0, Some(29)))
        .unwrap();
    let s = text(term.backend().buffer());
    assert!(s.contains("DEPENDS"));
    assert!(s.contains("n29"));
    assert!(s.contains("n28"));
}
#[test]
fn long_graph_edges_and_horizontal_scroll() {
    let ns = nodes(&[("a", &[]), ("b", &["a"]), ("c", &["b", "a"])]);
    let g = graph::layout(&ns);
    assert_routes_avoid_labels(&g);
    let mut term = Terminal::new(TestBackend::new(12, 12)).unwrap();
    term.draw(|f| graph::draw(f, f.area(), &ns, &theme("ember"), 0, 100, None))
        .unwrap();
    assert!(text(term.backend().buffer()).contains("c"));
    let mut app = snapshot::demo(Config::default());
    app.detail.graph = (0..8)
        .map(|i| Node {
            id: format!("long-node-{i}"),
            depends: if i == 0 {
                vec![]
            } else {
                vec![format!("long-node-{}", i - 1)]
            },
            state: ItemState::Waiting,
        })
        .collect();
    key(&mut app, KeyCode::Char('l'));
    assert_eq!(app.graph_scroll, 4);
    key(&mut app, KeyCode::Char('h'));
    assert_eq!(app.graph_scroll, 0);
}
fn pre_text(html: &str) -> String {
    let pre = html
        .split("<pre ")
        .nth(1)
        .unwrap()
        .split_once('>')
        .unwrap()
        .1
        .split("</pre>")
        .next()
        .unwrap();
    let mut out = String::new();
    let mut tag = false;
    for c in pre.chars() {
        if c == '<' {
            tag = true;
        } else if c == '>' {
            tag = false;
        } else if !tag {
            out.push(c);
        }
    }
    out.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}
#[test]
fn html_is_escaped_standalone_and_matches_backend_for_every_screen_theme_size() {
    let mut app = snapshot::demo(Config::default());
    app.compose.intent = "<script> & 'hello' 型の整理".into();
    for name in theme::NAMES {
        app.theme = theme(name);
        for screen in [
            Screen::Fleet,
            Screen::Compose,
            Screen::Catalogs,
            Screen::Runs,
        ] {
            app.screen = screen;
            for (w, h) in [(120, 36), (80, 24)] {
                app.update(Msg::Resize(w, h));
                let b = snapshot::buffer(&app, w, h).unwrap();
                let html = snapshot::html(&b, &app.theme);
                assert!(html.starts_with("<!doctype html>"));
                assert!(html.ends_with("</pre></body></html>\n"));
                assert!(!html.contains("<script>"));
                assert_eq!(
                    html.matches("<span ").count(),
                    html.matches("</span>").count()
                );
                assert_eq!(pre_text(&html), text(&b));
                assert_eq!(
                    pre_text(&html)
                        .lines()
                        .map(str::trim_end)
                        .collect::<Vec<_>>()
                        .join("\n"),
                    crate::runtime::text_frame(&app, w, h).unwrap()
                );
                for row in pre_text(&html).lines() {
                    assert_eq!(row.width(), w as usize);
                }
            }
        }
    }
}
#[test]
fn refresh_keeps_selection_detail_and_scroll_by_item_key() {
    let mut app = snapshot::demo(Config::default());
    app.update(Msg::Resize(80, 24));
    for _ in 0..5 {
        key(&mut app, KeyCode::Down);
    }
    let key = app.visible[app.selected].key.clone();
    app.update(Msg::Details(
        key.clone(),
        Detail {
            activity: "keep this visible".into(),
            ..Default::default()
        },
    ));
    let top = app.visible[app.fleet_scroll].key.clone();
    let source = Source::of(app.visible[app.selected].source);
    let rows = app.fleet[&source].clone();
    app.update(Msg::Snapshot(
        source,
        Snapshot::Fleet(SourceSnapshot {
            items: rows,
            fetched_ms: app.now,
            ..Default::default()
        }),
    ));
    assert_eq!(app.visible[app.selected].key, key);
    assert_eq!(app.detail.activity, "keep this visible");
    assert_eq!(app.visible[app.fleet_scroll].key, top);
}
#[test]
fn empty_loading_failed_and_stale_states_are_visible() {
    let mut app = App::new(Config::default(), "/fixture".into(), 10000);
    app.theme = theme("ember");
    let s = text(&snapshot::buffer(&app, 120, 36).unwrap());
    assert!(s.contains("No fleet items"));
    assert!(s.contains("runs loading"));
    app.update(Msg::Snapshot(
        Source::Runs,
        Snapshot::Fleet(SourceSnapshot {
            items: vec![item(ItemState::Running, "cached")],
            fetched_ms: 10000,
            ..Default::default()
        }),
    ));
    app.update(Msg::Snapshot(
        Source::Runs,
        Snapshot::Fleet(SourceSnapshot {
            error: Some("unavailable".into()),
            fetched_ms: 130000,
            ..Default::default()
        }),
    ));
    app.update(Msg::Tick(130000));
    let s = text(&snapshot::buffer(&app, 120, 36).unwrap());
    assert!(s.contains("stale 2m"));
    assert!(s.contains("cached"));
    assert!(s.contains("runs: unavailable"));
    assert_eq!(app.freshness[&Source::Runs].at, 10000);
}
#[test]
fn reduce_motion_freezes_glyph_and_skips_fade() {
    let mut t = theme("ember");
    assert_ne!(
        t.glyph(ItemState::Running, 0),
        t.glyph(ItemState::Running, 250)
    );
    assert_ne!(t.selected(0).bg, t.selected(150).bg);
    t.reduce_motion = true;
    assert_eq!(
        t.glyph(ItemState::Running, 0),
        t.glyph(ItemState::Running, 250)
    );
    assert_eq!(t.selected(0).bg, t.selected(150).bg);
}
#[test]
fn chips_and_modal_use_tinted_surfaces() {
    let t = theme("paper");
    let chip = widgets::chip("review", true, true, &t);
    assert_eq!(chip.style.bg, Some(t.color(&t.palette.selected)));
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal
        .draw(|f| {
            widgets::modal(
                f,
                widgets::Modal {
                    title: "Confirm",
                    lines: vec![Line::from("Enter dispatch")],
                    pinned: vec![],
                },
                0,
                &t,
            );
        })
        .unwrap();
    let b = terminal.backend().buffer();
    assert!(text(b).contains("Enter dispatch"));
    assert!(
        b.content
            .iter()
            .any(|c| c.bg == t.color(&t.palette.selected))
    );
}

#[test]
fn wide_selected_strip_keeps_background_through_continuation_cells() {
    let t = theme("ember");
    let mut terminal = Terminal::new(TestBackend::new(80, 1)).unwrap();
    let frame = terminal
        .draw(|f| {
            widgets::strip(
                f,
                f.area(),
                Strip {
                    item: &item(ItemState::Running, "型の整理"),
                    selected: true,
                    stale: false,
                    times: &[],
                    now: 121000,
                    elapsed: 150,
                },
                &t,
            )
        })
        .unwrap();
    for cell in &frame.buffer.content {
        assert_eq!(cell.bg, t.color(&t.palette.selected));
    }
    // Backend diffs omit continuation cells: the leading double-width glyph paints them.
    let b = terminal.backend().buffer();
    let mut x = 0;
    while x < 80 {
        let cell = &b[(x, 0)];
        assert_eq!(cell.bg, t.color(&t.palette.selected));
        x += cell.symbol().width().max(1) as u16;
    }
}

#[test]
fn catalog_and_run_selections_fade_and_demo_exports_are_settled() {
    let mut app = snapshot::demo(Config::default());
    app.theme = theme("ember");
    let b = snapshot::buffer(&app, 120, 36).unwrap();
    assert!(
        b.content
            .iter()
            .any(|c| c.bg == app.theme.color(&app.theme.palette.selected))
    );
    for screen in [Screen::Catalogs, Screen::Runs] {
        app.screen = screen;
        key(&mut app, KeyCode::Down);
        assert_eq!(app.selection_at, app.now);
        let b = snapshot::buffer(&app, 120, 36).unwrap();
        let y = if screen == Screen::Catalogs { 7 } else { 8 };
        assert_eq!(b[(1, y)].bg, app.theme.color(&app.theme.palette.page));
        app.update(Msg::Tick(app.now + 150));
        let b = snapshot::buffer(&app, 120, 36).unwrap();
        assert_eq!(b[(1, y)].bg, app.theme.color(&app.theme.palette.selected));
    }
}

#[test]
fn style2_four_attention_groups_source_cycle_and_quiet_dimming() {
    let mut app = snapshot::demo(Config::default());
    app.theme = theme("ember");
    app.selected = 0;
    let b = snapshot::buffer(&app, 120, 36).unwrap();
    let left = (0..36)
        .map(|y| (1..57).map(|x| b[(x, y)].symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    let headings = [
        "NEEDS YOU  1",
        "FAILED / BLOCKED  2",
        "RUNNING  2",
        "WAITING  1",
        "QUIET  4",
    ];
    let positions: Vec<_> = headings
        .iter()
        .map(|s| {
            assert_eq!(left.matches(s).count(), 1, "{left}");
            left.find(s).unwrap()
        })
        .collect();
    assert!(positions.windows(2).all(|p| p[0] < p[1]));
    for i in &app.visible {
        assert_eq!(
            app.group_name(i),
            match i.state {
                _ if crate::needs::is_attention(i) => "needs you",
                ItemState::Failed | ItemState::Blocked => "failed / blocked",
                ItemState::Running => "running",
                ItemState::Waiting => "waiting",
                _ => "quiet",
            }
        );
    }
    let quiet_row = (4..34)
        .find(|y| {
            (1..57)
                .map(|x| b[(x, *y)].symbol())
                .collect::<String>()
                .contains("nightly-tidy")
        })
        .unwrap();
    assert!(b[(8, quiet_row)].modifier.contains(Modifier::DIM));
    for filter in [
        "hk", "tm", "kb", "cx", "cl", "he", "op", "dg", "cr", "ai", "all",
    ] {
        key(&mut app, KeyCode::Tab);
        assert_eq!(app.source_filter(), filter);
        assert!(filter == "all" || app.visible.iter().all(|i| theme::tag(i.source) == filter));
        let b = snapshot::buffer(&app, 120, 36).unwrap();
        let header = (1..57).map(|x| b[(x, 4)].symbol()).collect::<String>();
        assert!(header.contains(&format!(" {filter} ")), "{header}");
    }
    app.group = Some(Source::Dags);
    app.update(Msg::Snapshot(
        Source::Dags,
        Snapshot::Fleet(SourceSnapshot {
            items: vec![],
            fetched_ms: app.now,
            ..Default::default()
        }),
    ));
    let s = text(&snapshot::buffer(&app, 120, 36).unwrap());
    assert!(!s.contains("NEEDS YOU  0"));
}

#[test]
fn style2_strip_priority_at_120_100_80_and_eight_trace_cells() {
    let t = theme("ember");
    for terminal_width in [120, 100, 80] {
        let width = if terminal_width < theme::NARROW {
            terminal_width - 2
        } else {
            theme::list_width(terminal_width) - 2
        };
        let mut term = Terminal::new(TestBackend::new(terminal_width, 3)).unwrap();
        term.draw(|f| {
            for (y, state, reason) in [
                (0, ItemState::NeedsYou, true),
                (1, ItemState::Running, false),
                (2, ItemState::Running, true),
            ] {
                let mut i = item(state, &"Long title needing space ".repeat(10));
                i.detail = "model-name-that-needs-width".into();
                if reason {
                    i.attention = Some(
                        "Approval requires a human to review supporting evidence before dispatch"
                            .into(),
                    );
                }
                widgets::strip(
                    f,
                    Rect::new(0, y, width, 1),
                    Strip {
                        item: &i,
                        selected: false,
                        stale: false,
                        times: &[],
                        now: 121000,
                        elapsed: 150,
                    },
                    &t,
                );
            }
        })
        .unwrap();
        let b = term.backend().buffer();
        let rows: Vec<_> = (0..3)
            .map(|y| (0..width).map(|x| b[(x, y)].symbol()).collect::<String>())
            .collect();
        for row in &rows {
            assert_eq!(row.width(), width as usize);
            assert!(row.ends_with("  2m"), "{terminal_width}: {row}");
        }
        for row in [&rows[0], &rows[2]] {
            let start = row
                .find("Approval requires a hum")
                .expect("at least 23 reason characters plus ellipsis");
            assert!(row[start..row.len() - 4].width() >= 24);
            assert!(row.contains('…'));
        }
        for row in &rows[1..] {
            assert_eq!(row.matches('▁').count(), 8, "{row}");
        }
        let row = &rows[1];
        if width < 64 {
            assert!(!row.contains("model-name"));
            assert!(row.contains("Long title needing space"));
        }
    }
}

#[test]
fn style2_catalog_details_tabs_pricing_profile_chain_skill_wrap() {
    let mut app = snapshot::demo(Config::default());
    snapshot::dense_catalogs(&mut app);
    app.theme = theme("ember");
    app.screen = Screen::Catalogs;
    let b = snapshot::buffer(&app, 120, 36).unwrap();
    let s = text(&b);
    for field in [
        "Routes 5,012 · Profiles 36 · Skills 171",
        "id  auto/best-free",
        "group  auto",
        "context  128000",
        "base URL  http://127.0.0.1:20128/v1",
        "pinned  yes",
        "prompt_route",
        "plan_route",
        "route_for_free",
        "input  0",
        "output  0",
        "probe  ok",
        "latency  183 ms",
        "served  provider/compact-9b",
    ] {
        assert!(s.contains(field), "missing {field}: {s}");
    }
    assert_eq!(b[(1, 2)].fg, app.theme.color(&app.theme.palette.accent));
    assert_eq!(b[(57, 4)].symbol(), "│");
    app.catalog = 1;
    let b = snapshot::buffer(&app, 120, 36).unwrap();
    let s = text(&b);
    for field in [
        "model  auto/best-free",
        "provider  router",
        "Fallback chain",
        "local / qwythos-9b",
        "provider / reasoner/pro",
        "max turns  24",
        "children  4",
        "research  router / auto/best-free",
        "code  local / qwythos-9b",
        "memory  fixture-memory",
    ] {
        assert!(s.contains(field), "missing {field}: {s}");
    }
    assert_eq!(s.matches('↓').count(), 2);
    assert_eq!(b[(16, 2)].fg, app.theme.color(&app.theme.palette.accent));
    app.catalog = 2;
    app.skills[0].description = "Check claims against the original evidence, preserve citations, explain uncertainty clearly, and finish by listing every unresolved question for the reviewer.".into();
    let b = snapshot::buffer(&app, 120, 36).unwrap();
    let right = (4..34)
        .map(|y| (60..119).map(|x| b[(x, y)].symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(right.contains(&app.skills[0].description), "{right}");
    assert!(right.contains("/fixture/skills/review/SKILL.md"));
    app.catalog = 0;
    app.probes.get_mut("auto/best-free").unwrap().error = Some("probe timed out".into());
    let s = text(&snapshot::buffer(&app, 120, 36).unwrap());
    assert!(s.contains("probe  error") && s.contains("probe timed out"));
}

#[test]
fn style2_graphs_round_corners_clear_verticals_and_never_cross_labels() {
    let nine = snapshot::dag9();
    let cases = [
        nodes(&[("a", &[]), ("b", &["a"]), ("c", &["b"])]),
        nodes(&[("a", &[]), ("b", &["a"]), ("c", &["a"]), ("d", &["b", "c"])]),
        nodes(&[("a", &[]), ("b", &["a"]), ("c", &["b", "a"])]),
        nine.nodes
            .iter()
            .map(|n| Node {
                id: n.id.clone(),
                depends: n.depends_on.clone(),
                state: ItemState::Waiting,
            })
            .collect(),
    ];
    let t = theme("ember");
    assert_eq!(
        [t.edge(6), t.edge(12), t.edge(3), t.edge(9)],
        ["╭", "╮", "╰", "╯"]
    );
    for (index, ns) in cases.iter().enumerate() {
        let g = graph::layout(ns);
        assert_routes_avoid_labels(&g);
        if index == 3 {
            assert_eq!(g.nodes.len(), 9);
            assert_eq!(g.nodes.iter().map(|n| n.depth).max(), Some(3));
        }
        for edge in &g.edges {
            for pair in edge
                .windows(2)
                .filter(|p| p[0].0 == p[1].0 && p[0].1 != p[1].1)
            {
                for n in &g.nodes {
                    if (pair[0].1.min(pair[1].1)..=pair[0].1.max(pair[1].1)).contains(&n.y) {
                        let x = pair[0].0;
                        assert!(
                            x + 1 < n.x || x > n.x + n.width,
                            "vertical touches {}",
                            ns[n.index].id
                        );
                    }
                }
            }
        }
        let mut term = Terminal::new(TestBackend::new(g.width, g.height)).unwrap();
        term.draw(|f| graph::draw(f, f.area(), ns, &t, 0, 0, None))
            .unwrap();
        let s = text(term.backend().buffer());
        assert!(!s.chars().any(|c| "┌┐└┘".contains(c)), "{s}");
        assert!(s.contains('▶'));
        if index > 0 {
            assert!(s.chars().any(|c| "╭╮╰╯".contains(c)), "{s}");
        }
        for n in ns {
            assert!(s.contains(&n.id));
        }
    }
}

#[test]
fn style2_detail_sources_and_continuous_rail_through_last_body_row() {
    let mut app = snapshot::demo(Config::default());
    for (source, label) in [
        (SourceKind::OmhDag, "omh dag"),
        (SourceKind::HskTask, "hsk task"),
        (SourceKind::Tmux, "tmux pane"),
        (SourceKind::Kanban, "kanban card"),
        (SourceKind::Codex, "codex session"),
    ] {
        app.selected = app.visible.iter().position(|i| i.source == source).unwrap();
        for (width, height) in [(120, 36), (100, 36), (80, 24)] {
            let b = snapshot::buffer(&app, width, height).unwrap();
            assert!(text(&b).contains(label));
            let top = if width < 100 {
                4 + (height - 6) / 2 + 1
            } else {
                4
            };
            for y in top..height - 1 {
                assert_eq!(b[(width - 1, y)].symbol(), "│", "{width} row {y}");
            }
        }
    }
}

#[test]
fn style2_compose_summary_tools_route_wrapping_and_dense_data() {
    let mut app = snapshot::demo(Config::default());
    snapshot::dense_fleet(&mut app);
    assert_eq!(app.visible.len(), 40);
    assert_eq!(app.detail.graph.len(), 4);
    assert_eq!(app.detail.facts["route"], "auto/best-free");
    let fleet = text(&snapshot::buffer(&app, 160, 48).unwrap());
    for heading in [
        "NEEDS YOU  4",
        "FAILED / BLOCKED  8",
        "RUNNING  8",
        "WAITING  4",
        "QUIET  16",
    ] {
        assert!(fleet.contains(heading));
    }
    app.compose.draft = Some(snapshot::dag9());
    app.screen = Screen::Compose;
    let b = snapshot::buffer(&app, 160, 48).unwrap();
    let s = text(&b);
    for value in [
        "9 tasks · 4 levels · routes: auto/best-free",
        "tools  read_file, search",
        "route  auto/best-free",
        "free",
    ] {
        assert!(s.contains(value), "{s}");
    }
    let right = (4..46)
        .map(|y| (79..159).map(|x| b[(x, y)].symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        right.contains(&app.compose.draft.as_ref().unwrap().nodes[0].prompt),
        "{right}"
    );
}

#[test]
fn style2_html_reserves_terminal_columns_for_wide_glyphs_and_rules() {
    let mut app = snapshot::demo(Config::default());
    app.theme = theme("ember");
    let b = snapshot::buffer(&app, 120, 36).unwrap();
    let html = snapshot::html(&b, &app.theme);
    assert!(html.contains("display:inline-block;width:2ch;"));
    assert!(html.contains("display:inline-block;width:1ch;"));
    assert_eq!(pre_text(&html), text(&b));
    for y in 4..35 {
        assert_eq!(b[(119, y)].symbol(), "│");
    }
}

#[test]
fn style2_pan_reaches_last_cell_and_table_summary_keeps_depth() {
    let mut app = snapshot::demo(Config::default());
    let ns = (0..30)
        .map(|i| Node {
            id: format!("node-{i}"),
            depends: if i == 0 {
                vec![]
            } else {
                vec![format!("node-{}", i - 1)]
            },
            state: ItemState::Waiting,
        })
        .collect::<Vec<_>>();
    app.detail.graph = ns[..8].to_vec();
    for width in [120, 100, 80] {
        app.update(Msg::Resize(width, 36));
        for _ in 0..100 {
            key(&mut app, KeyCode::Char('l'));
        }
        let pane = if width < 100 {
            width - 3
        } else {
            width - theme::list_width(width) - 5
        };
        assert_eq!(
            app.graph_scroll,
            graph::layout(&app.detail.graph).width - pane
        );
    }
    app.screen = Screen::Compose;
    app.compose.draft = Some(hsk_plan::DagDraft {
        nodes: ns
            .iter()
            .map(|n| hsk_plan::DraftNode {
                output_file: None,
                id: n.id.clone(),
                title: n.id.clone(),
                prompt: "Check evidence".into(),
                depends_on: n.depends.clone(),
                tools: vec![],
                suggested_cost: hsk_plan::SuggestedCost::Free,
            })
            .collect(),
    });
    app.update(Msg::Resize(160, 48));
    let s = text(&snapshot::buffer(&app, 160, 48).unwrap());
    assert!(s.contains("30 tasks · 30 levels"), "{s}");
}

#[test]
fn source_counts_only_in_modal() {
    let mut app = snapshot::demo(Config::default());
    for screen in [
        Screen::Fleet,
        Screen::Compose,
        Screen::Catalogs,
        Screen::Runs,
    ] {
        app.screen = screen;
        let s = text(&snapshot::buffer(&app, 120, 36).unwrap());
        assert!(!s.contains("runs:"), "{s}");
        app.source_status = true;
        let s = text(&snapshot::buffer(&app, 120, 36).unwrap());
        assert!(s.contains("runs:") && s.contains("age"), "{s}");
        app.source_status = false;
    }
}

#[test]
fn boards_is_fourth_catalog() {
    let mut app = snapshot::demo(Config::default());
    app.screen = Screen::Catalogs;
    for _ in 0..3 {
        app.update(Msg::Key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)));
    }
    assert_eq!(app.catalog, 3);
    assert!(text(&snapshot::buffer(&app, 120, 36).unwrap()).contains("Boards"));
}

#[test]
fn all_graph_fixtures_have_shared_trunks_and_distinct_arrows() {
    let mut fan = nodes(&[("root", &[])]);
    fan.extend((0..6).map(|i| Node {
        id: format!("n{i}"),
        depends: vec!["root".into()],
        state: ItemState::Waiting,
    }));
    let fixtures = [
        nodes(&[("a", &[]), ("b", &["a"]), ("c", &["b"])]),
        nodes(&[("a", &[]), ("b", &["a"]), ("c", &["a"]), ("d", &["b", "c"])]),
        fan,
        nodes(&[("a", &[]), ("b", &["a"]), ("c", &[]), ("d", &["c"])]),
        snapshot::dag9()
            .nodes
            .into_iter()
            .map(|n| Node {
                id: n.id,
                depends: n.depends_on,
                state: ItemState::Waiting,
            })
            .collect(),
        nodes(&[("a", &[]), ("b", &["a"]), ("c", &["b"]), ("d", &["c", "a"])]),
    ];
    for ns in fixtures {
        let g = graph::layout(&ns);
        let mut term = Terminal::new(TestBackend::new(g.width, g.height)).unwrap();
        term.draw(|f| graph::draw(f, f.area(), &ns, &theme("ember"), 0, 0, None))
            .unwrap();
        let b = term.backend().buffer();
        let s = text(b);
        assert!(!s.chars().any(|c| "┌┐└┘".contains(c)), "{s}");
        assert_eq!(
            s.matches('▶').count(),
            g.edges.len(),
            "one visible arrow per edge\n{s}"
        );
        for y in 0..g.height {
            for x in 0..g.width.saturating_sub(1) {
                let vertical = |s: &str| s.chars().any(|c| "│┬┴├┤┼╭╮╰╯".contains(c));
                assert!(
                    !(vertical(b[(x, y)].symbol()) && vertical(b[(x + 1, y)].symbol())),
                    "adjacent verticals\n{s}"
                );
            }
        }
        for p in &g.nodes {
            for y in p.top.saturating_sub(1)..=(p.top + p.height).min(g.height - 1) {
                for x in p.x.saturating_sub(1)..=(p.x + p.width).min(g.width - 1) {
                    assert!(
                        !b[(x, y)]
                            .symbol()
                            .chars()
                            .any(|c| "─│┬┴├┤┼╭╮╰╯▶".contains(c)),
                        "line touches pill\n{s}"
                    );
                }
            }
        }
        // Every nontrivial vertical segment uses the same x within its layer gap.
        let mut trunks = std::collections::BTreeMap::<usize, BTreeSet<u16>>::new();
        for e in &g.edges {
            assert_eq!(b[*e.last().unwrap()].symbol(), "▶");
            for seg in e
                .windows(2)
                .filter(|s| s[0].0 == s[1].0 && s[0].1 != s[1].1)
            {
                let x = seg[0].0;
                let layer = g
                    .nodes
                    .iter()
                    .filter(|p| p.x + p.width < x)
                    .map(|p| p.depth)
                    .max()
                    .unwrap();
                trunks.entry(layer).or_default().insert(x);
            }
        }
        assert!(trunks.values().all(|xs| xs.len() == 1), "{s}");
    }
}
