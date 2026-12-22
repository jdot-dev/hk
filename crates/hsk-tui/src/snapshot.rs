//! Standalone exports from the same cell buffer used by the terminal.
use crate::{Config, Error, app::*, render, runtime, theme};
use hsk_sources::{
    FleetItem, ItemState, SourceKind, SourceSnapshot,
    routes::{Cost, Route},
};
use ratatui::{
    Terminal,
    backend::TestBackend,
    buffer::Buffer,
    style::{Color, Modifier},
};
use std::{fs, path::PathBuf};
use unicode_width::UnicodeWidthStr;

/// Options for a single standalone HTML frame.
#[derive(Clone, Debug)]
pub struct SnapshotOptions {
    /// Destination HTML file.
    pub path: PathBuf,
    /// fleet, compose, catalogs, runs, or needs-you.
    pub screen: String,
    /// Terminal cell width.
    pub width: u16,
    /// Terminal cell height.
    pub height: u16,
    /// Optional palette override.
    pub theme: Option<String>,
    /// Use synthetic in-memory data without opening sources or real home paths.
    pub demo: bool,
    /// Override configured glyphs with ASCII.
    pub ascii: bool,
}
/// Render exactly one frame. Ratatui's in-memory backend is infallible.
pub(crate) fn draw(
    width: u16,
    height: u16,
    paint: impl FnOnce(&mut ratatui::Frame<'_>),
) -> Terminal<TestBackend> {
    let Ok(mut terminal) = Terminal::new(TestBackend::new(width, height));
    let Ok(_) = terminal.draw(paint);
    terminal
}

pub(crate) fn buffer(app: &App, width: u16, height: u16) -> Result<Buffer, Error> {
    let terminal = draw(width, height, |f| render::draw(f, app));
    Ok(terminal.backend().buffer().clone())
}
pub(crate) fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
fn css(c: Color) -> Option<String> {
    let (r, g, b) = match c {
        Color::Reset => return None,
        Color::Rgb(r, g, b) => (r, g, b),
        Color::Indexed(i) => theme::indexed_rgb(i),
        _ => {
            let i = match c {
                Color::Black => 0,
                Color::Red => 1,
                Color::Green => 2,
                Color::Yellow => 3,
                Color::Blue => 4,
                Color::Magenta => 5,
                Color::Cyan => 6,
                Color::Gray => 7,
                Color::DarkGray => 8,
                Color::LightRed => 9,
                Color::LightGreen => 10,
                Color::LightYellow => 11,
                Color::LightBlue => 12,
                Color::LightMagenta => 13,
                Color::LightCyan => 14,
                _ => 15,
            };
            theme::indexed_rgb(i)
        }
    };
    Some(format!("#{r:02X}{g:02X}{b:02X}"))
}
pub(crate) fn html(b: &Buffer, t: &theme::Theme) -> String {
    let mut out = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>HK snapshot</title><style>body{{background:{};color:{};padding:24px}}pre{{font-family:ui-monospace,'DejaVu Sans Mono',Consolas,monospace;font-size:14px;line-height:1.5;white-space:pre;width:max-content;font-variant-ligatures:none}}span{{}}</style></head><body><pre role=\"img\" aria-label=\"HK cockpit\">",
        t.palette.page, t.palette.text
    );
    for y in b.area.y..b.area.bottom() {
        let mut x = b.area.x;
        while x < b.area.right() {
            let cell = &b[(x, y)];
            // Browser fallback glyph metrics need not match terminal cell widths.
            // Reserve the logical columns so every later cell remains on the grid.
            let mut style = format!(
                "display:inline-block;width:{}ch;",
                cell.symbol().width().max(1)
            );
            if let Some(c) = css(cell.fg) {
                style.push_str(&format!("color:{c};"));
            }
            if let Some(c) = css(cell.bg) {
                style.push_str(&format!("background-color:{c};"));
            }
            if cell.modifier.contains(Modifier::BOLD) {
                style.push_str("font-weight:bold;");
            }
            if cell.modifier.contains(Modifier::ITALIC) {
                style.push_str("font-style:italic;");
            }
            if cell.modifier.contains(Modifier::DIM) {
                style.push_str("opacity:0.65;");
            }
            if cell.modifier.contains(Modifier::REVERSED) {
                style.push_str("text-decoration:underline;");
            }
            out.push_str(&format!(
                "<span style=\"{style}\">{}</span>",
                escape(cell.symbol())
            ));
            x += cell.symbol().width().max(1) as u16;
        }
        if y + 1 < b.area.bottom() {
            out.push('\n');
        }
    }
    out.push_str("</pre></body></html>\n");
    out
}
pub(crate) fn check_size((width, height): (u16, u16)) -> Result<(), Error> {
    if width == 0 || height == 0 || width > 500 || height > 200 {
        return Err(Error::Invalid("size must be 1..500 by 1..200".into()));
    }
    Ok(())
}

fn style(c: &mut Config, palette: Option<String>, ascii: bool) -> Result<(), Error> {
    if let Some(name) = palette {
        if !theme::NAMES.contains(&name.as_str()) {
            return Err(Error::Invalid("unknown theme".into()));
        }
        c.theme = name;
    }
    if ascii {
        c.glyphs = "ascii".into();
    }
    Ok(())
}

fn demo_app(
    config_path: Option<PathBuf>,
    screen: &str,
    size: (u16, u16),
    theme: Option<String>,
    ascii: bool,
) -> Result<App, Error> {
    check_size(size)?;
    let start: runtime::StartScreen = screen.parse()?;
    let mut c = match config_path {
        Some(path) => Config::load_with_env_default(&path, None)?,
        None => Config::default(),
    };
    c.runtime = crate::RuntimeConfig::from_environment(&hsk_sources::Environment::capture());
    style(&mut c, theme, ascii)?;
    let mut app = demo(c);
    match screen {
        "fleet-dense" => dense_fleet(&mut app),
        "fleet-acceptance" => acceptance_fleet(&mut app),
        "compose-dag9" => app.compose.draft = Some(dag9()),
        "catalogs" | "catalogs-routes" | "catalogs-profiles" | "catalogs-skills"
        | "catalogs-boards" => dense_catalogs(&mut app),
        "runs" => demo_tasks(&mut app),
        _ => {}
    }
    start.apply(&mut app);
    app.selection_at = app.now.saturating_sub(150);
    app.update(Msg::Resize(size.0, size.1));
    Ok(app)
}

/// Render a single synthetic text frame without starting readers, workers or an event loop.
pub fn demo_text(
    config_path: Option<PathBuf>,
    screen: &str,
    size: (u16, u16),
    theme: Option<String>,
    ascii: bool,
) -> Result<String, Error> {
    let app = demo_app(config_path, screen, size, theme, ascii)?;
    Ok(runtime::text_frame(&app, size.0, size.1)?)
}

/// Export a pure rendered frame; demo mode never loads config, credentials or sources implicitly.
pub async fn export_html(config_path: Option<PathBuf>, o: SnapshotOptions) -> Result<(), Error> {
    let size = (o.width, o.height);
    let mut app = if o.demo {
        demo_app(config_path, &o.screen, size, o.theme, o.ascii)?
    } else {
        check_size(size)?;
        let start: runtime::StartScreen = o.screen.parse()?;
        let environment = hsk_sources::Environment::capture();
        let startup = crate::RuntimeConfig::from_environment(&environment);
        let mut c = Config::load(
            &config_path.unwrap_or_else(|| startup.config_path()),
            startup,
        )?;
        style(&mut c, o.theme, o.ascii)?;
        let environment = c.environment(environment)?;
        let backends = runtime::Backends {
            http: std::sync::Arc::new(hsk_sources::RealHttpGet {
                environment: environment.clone(),
            }),
            environment,
            ..Default::default()
        };
        let mut app = runtime::snapshot_app(c, backends, std::env::current_dir()?).await;
        start.apply(&mut app);
        app.selection_at = app.now.saturating_sub(150);
        app.update(Msg::Resize(o.width, o.height));
        app
    };
    // HTML is a truecolour medium; NO_COLOR remains authoritative.
    if app.theme.depth != theme::Depth::None {
        app.theme.depth = theme::Depth::True;
    }
    fs::write(o.path, html(&buffer(&app, o.width, o.height)?, &app.theme))?;
    Ok(())
}
fn demo_tasks(app: &mut App) {
    let now = app.now;
    let rows = app.fleet.entry(Source::Runs).or_default();
    for (i, (state, title, detail)) in [
        (
            ItemState::Running,
            "Check source references",
            "local / qwythos-9b",
        ),
        (
            ItemState::Blocked,
            "Draft findings",
            "waiting for references",
        ),
        (
            ItemState::Blocked,
            "Review the evidence",
            "waiting for draft",
        ),
        (ItemState::Done, "Gather project notes", "accepted"),
    ]
    .into_iter()
    .enumerate()
    {
        let key = format!("research:task:{i}");
        if state == ItemState::Running {
            app.activity.insert(
                key.clone(),
                vec![now - 81000, now - 43000, now - 32000, now - 2000],
            );
        }
        rows.push(FleetItem {
            key,
            source: SourceKind::HskTask,
            title: title.into(),
            state,
            detail: detail.into(),
            updated_ms: now - 15000 * (i as u64 + 1),
            parent: Some("research".into()),
            attention: None,
            open_hint: None,
            model_evidence: None,
            origin: Default::default(),
        });
    }
    app.refilter();
}
pub(crate) fn demo(mut c: Config) -> App {
    c.prompt_route = "auto/best-free".into();
    c.plan_route = "auto/best-free".into();
    c.leaf_route = "qwythos-9b".into();
    c.route_for_free = "auto/best-free".into();
    c.route_for_local = "qwythos-9b".into();
    c.route_for_paid = "reasoner/pro".into();
    c.sources.pinned_routes = vec!["auto/best-free".into()];
    // Private board names never reach the catalog, so the demo shows exclusion with a public one.
    c.sources.exclude_boards.push("archive".into());
    let now = 1795694671000;
    let mut app = App::new(c, PathBuf::from("/fixture/project"), now);
    app.update(Msg::Snapshot(
        Source::Boards,
        Snapshot::Boards(SourceSnapshot {
            items: ["archive", "default", "engineering", "research"]
                .map(str::to_owned)
                .to_vec(),
            fetched_ms: now,
            ..Default::default()
        }),
    ));
    let rows = [
        (
            ItemState::NeedsYou,
            SourceKind::Kanban,
            "Review vendor contract summary",
            "needs approval",
            840,
        ),
        (
            ItemState::Failed,
            SourceKind::HskTask,
            "index-rebuild / verify",
            "worker exited 1",
            75,
        ),
        (
            ItemState::Blocked,
            SourceKind::OmhDag,
            "Research brief",
            "waiting for evidence",
            120,
        ),
        (
            ItemState::Running,
            SourceKind::HskTask,
            "refactor-auth / extract-types",
            "qwythos-9b",
            120,
        ),
        (
            ItemState::Running,
            SourceKind::Tmux,
            "Kernel / 型の整理",
            "editor",
            45,
        ),
        (
            ItemState::Waiting,
            SourceKind::Codex,
            "Integration review",
            "general",
            180,
        ),
        (
            ItemState::Done,
            SourceKind::HskRun,
            "nightly-tidy / 12 of 12",
            "auto/best-free",
            3600,
        ),
        (
            ItemState::Cancelled,
            SourceKind::HskTask,
            "old-import / cancelled",
            "local",
            7200,
        ),
        (
            ItemState::Idle,
            SourceKind::Tmux,
            "Notes and scratchpad",
            "shell",
            900,
        ),
        (
            ItemState::Unknown,
            SourceKind::Codex,
            "Imported session",
            "state unavailable",
            360,
        ),
    ];
    for (index, (state, source, title, detail, seconds)) in rows.into_iter().enumerate() {
        let item = FleetItem {
            key: format!("demo:{index}"),
            source,
            title: title.into(),
            state,
            detail: detail.into(),
            updated_ms: now - seconds * 1000,
            attention: matches!(
                state,
                ItemState::NeedsYou | ItemState::Blocked | ItemState::Failed
            )
            .then(|| detail.into()),
            open_hint: Some("hsk status /fixture/runs/research".into()),
            model_evidence: None,
            parent: None,
            origin: Default::default(),
        };
        app.fleet.entry(Source::of(source)).or_default().push(item);
    }
    let fleet = app.fleet.clone();
    for (source, items) in fleet {
        app.update(Msg::Snapshot(
            source,
            Snapshot::Fleet(SourceSnapshot {
                items,
                fetched_ms: now,
                ..Default::default()
            }),
        ));
    }
    for source in Source::ALL {
        app.freshness.insert(
            source,
            Freshness {
                count: app.fleet.get(&source).map_or(0, Vec::len),
                at: now,
                error: None,
            },
        );
    }
    app.update(Msg::Snapshot(
        Source::Routes,
        Snapshot::Routes(SourceSnapshot {
            items: vec![
                Route {
                    output_modalities: None,
                    base_url: "http://127.0.0.1:20128/v1".into(),
                    api_key_env: None,
                    id: "auto/best-free".into(),
                    group: "auto".into(),
                    context_length: Some(128000),
                    cost: Cost::Free,
                },
                Route {
                    output_modalities: None,
                    base_url: "http://127.0.0.1:20128/v1".into(),
                    api_key_env: None,
                    id: "qwythos-9b".into(),
                    group: "local".into(),
                    context_length: Some(32768),
                    cost: Cost::Local,
                },
                Route {
                    output_modalities: None,
                    base_url: "http://127.0.0.1:20128/v1".into(),
                    api_key_env: None,
                    id: "reasoner/pro".into(),
                    group: "provider".into(),
                    context_length: Some(200000),
                    cost: Cost::Paid,
                },
                Route {
                    output_modalities: None,
                    base_url: "http://127.0.0.1:20128/v1".into(),
                    api_key_env: None,
                    id: "experimental".into(),
                    group: "preview".into(),
                    context_length: None,
                    cost: Cost::Unknown,
                },
            ],
            fetched_ms: now,
            ..Default::default()
        }),
    ));
    app.pricing.insert(
        "auto/best-free".into(),
        [("input".into(), "0".into()), ("output".into(), "0".into())].into(),
    );
    app.probes.insert(
        "auto/best-free".into(),
        hsk_sources::routes::ProbeResult {
            id: "auto/best-free".into(),
            error: None,
            latency_ms: 183,
            served_model: Some("provider/compact-9b".into()),
        },
    );
    for name in ["general", "research"] {
        app.profiles.push(hsk_sources::profiles::ProfileEntry {
            name: name.into(),
            path: format!("/fixture/profiles/{name}").into(),
            reason: None,
        });
        app.profile_details.insert(name.into(), Ok(demo_profile()));
    }
    app.compose.intent =
        "Produce an evidence-backed research brief.\nKeep claims traceable to the inputs.".into();
    app.compose.route = "auto/best-free".into();
    app.compose.query = "kernel scheduling".into();
    app.compose.collection = "engineering".into();
    app.compose.draft = Some(hsk_plan::DagDraft {
        nodes: [
            (
                "gather",
                vec![],
                "Read the source notes and collect evidence.",
            ),
            (
                "summarise",
                vec!["gather"],
                "Summarise the verified findings.",
            ),
            ("extract", vec!["gather"], "Extract supporting references."),
            (
                "assemble",
                vec!["summarise", "extract"],
                "Write brief.md with citations and open questions.",
            ),
        ]
        .into_iter()
        .map(|(id, deps, prompt)| hsk_plan::DraftNode {
            output_file: None,
            id: id.into(),
            title: id.into(),
            prompt: prompt.into(),
            depends_on: deps.into_iter().map(str::to_owned).collect(),
            tools: vec![hsk_types::ToolName::ReadFile, hsk_types::ToolName::Search],
            suggested_cost: hsk_plan::SuggestedCost::Free,
        })
        .collect(),
    });
    app.compose.hits.push(Hit {
        snippet: hsk_sources::retrieval::Snippet {
            docid: "notes-12".into(),
            title: "Kernel design notes".into(),
            file: "design.md".into(),
            line: Some(12),
            score: 0.9,
            snippet: "Typed events are the evidence trail.".into(),
        },
        collection: "engineering".into(),
        checked: true,
    });
    app.skills.push(hsk_sources::skills::SkillRef {
        name: "review".into(),
        description: "Check claims against evidence".into(),
        path: PathBuf::from("/fixture/skills/review/SKILL.md"),
    });
    app.compose.skills.insert("review".into());
    app.quota = crate::quota_ui::Gauge::percent(42.0);
    app.update(Msg::Runs(vec![
        RunRow {
            key: "research".into(),
            dir: "/fixture/runs/research".into(),
            title: "research".into(),
            state: ItemState::Running,
            started: "2026-11-26T12:00:00Z".into(),
            counts: RunCounts {
                tasks: 4,
                running: 1,
                blocked: 2,
                done: 1,
                completed: 1,
                accepted: 1,
                wall_ms: 271000,
                ..Default::default()
            },
        },
        RunRow {
            key: "nightly-tidy".into(),
            dir: "/fixture/runs/nightly".into(),
            title: "nightly-tidy".into(),
            state: ItemState::Done,
            started: "2026-11-26T11:00:00Z".into(),
            counts: RunCounts {
                tasks: 12,
                done: 12,
                completed: 12,
                accepted: 12,
                finished: true,
                wall_ms: 18420,
                ..Default::default()
            },
        },
        RunRow {
            key: "review-api".into(),
            dir: "/fixture/runs/review-api".into(),
            title: "review-api".into(),
            state: ItemState::Done,
            started: "2026-11-26T10:24:00Z".into(),
            counts: RunCounts {
                tasks: 7,
                done: 7,
                completed: 7,
                accepted: 6,
                not_accepted: 1,
                finished: true,
                wall_ms: 64500,
                ..Default::default()
            },
        },
        RunRow {
            key: "index-docs".into(),
            dir: "/fixture/runs/index-docs".into(),
            title: "index-docs".into(),
            state: ItemState::Failed,
            started: "2026-11-25T18:02:00Z".into(),
            counts: RunCounts {
                tasks: 5,
                done: 4,
                completed: 5,
                timed_out: 1,
                finished: true,
                wall_ms: 124000,
                ..Default::default()
            },
        },
    ]));
    app.host = "demo".into();
    for (source, count) in [
        (Source::Profiles, app.profiles.len()),
        (Source::Skills, app.skills.len()),
    ] {
        app.freshness.insert(
            source,
            Freshness {
                count,
                at: now,
                error: None,
            },
        );
    }
    for item in &app.visible {
        if item.state == ItemState::Running {
            let times = [1, 2, 3, 6, 4, 3, 2, 1]
                .into_iter()
                .enumerate()
                .flat_map(|(bin, count)| {
                    (0..count).map(move |i| now - (7 - bin as u64) * 40_000 - i * 1000)
                })
                .collect();
            app.activity.insert(item.key.clone(), times);
        }
    }
    app.selected = app
        .visible
        .iter()
        .position(|i| i.source == SourceKind::OmhDag)
        .unwrap_or(0);
    app.detail.graph = app
        .compose
        .draft
        .as_ref()
        .map(|d| {
            d.nodes
                .iter()
                .enumerate()
                .map(|(i, n)| crate::graph::Node {
                    id: n.id.clone(),
                    depends: n.depends_on.clone(),
                    state: if i == 0 {
                        ItemState::Running
                    } else {
                        ItemState::Waiting
                    },
                })
                .collect()
        })
        .unwrap_or_default();
    app.detail.facts = [
        ("route", "auto/best-free"),
        ("turns", "3"),
        ("tokens", "1,240"),
        ("started", "12:00:00"),
        ("wall", "4m"),
        ("workdir", "/fixture/project"),
    ]
    .into_iter()
    .map(|(k, v)| (k.into(), v.into()))
    .collect();
    app.detail.evidence =
        "Evidence collection in progress. Results and receipt digests will appear here.".into();
    app.selection_at = app.now.saturating_sub(150);
    app
}

pub(crate) fn demo_profile() -> hsk_hermes::profile::ProfileConfig {
    use hsk_hermes::profile::*;
    ProfileConfig {
        model: Some(ModelConfig::Settings(ModelSettings {
            default: Some("auto/best-free".into()),
            provider: Some("router".into()),
            ..Default::default()
        })),
        fallback_providers: Some(vec![
            FallbackProvider {
                provider: Some("local".into()),
                model: Some("qwythos-9b".into()),
                ..Default::default()
            },
            FallbackProvider {
                provider: Some("provider".into()),
                model: Some("reasoner/pro".into()),
                ..Default::default()
            },
        ]),
        agent: Some(AgentConfig {
            max_turns: Some(24),
            ..Default::default()
        }),
        delegation: Some(DelegationConfig {
            max_concurrent_children: Some(4),
            routes: Some(
                [
                    (
                        "research".into(),
                        DelegationRoute {
                            model: Some("auto/best-free".into()),
                            provider: Some("router".into()),
                            ..Default::default()
                        },
                    ),
                    (
                        "code".into(),
                        DelegationRoute {
                            model: Some("qwythos-9b".into()),
                            provider: Some("local".into()),
                            ..Default::default()
                        },
                    ),
                ]
                .into(),
            ),
            ..Default::default()
        }),
        memory: Some(MemoryConfig {
            provider: Some("fixture-memory".into()),
            ..Default::default()
        }),
        ..Default::default()
    }
}
pub(crate) fn dense_catalogs(app: &mut App) {
    let mut routes = app.routes.clone();
    for i in routes.len()..5012 {
        routes.push(Route {
            output_modalities: None,
            id: format!("provider/model-{i:04}"),
            group: "provider".into(),
            context_length: Some(128000),
            base_url: "http://127.0.0.1:20128/v1".into(),
            api_key_env: None,
            cost: Cost::Paid,
        });
    }
    app.update(Msg::Snapshot(
        Source::Routes,
        Snapshot::Routes(SourceSnapshot {
            items: routes,
            fetched_ms: app.now,
            ..Default::default()
        }),
    ));
    for i in app.profiles.len()..36 {
        let name = format!("profile-{i:02}");
        app.profiles.push(hsk_sources::profiles::ProfileEntry {
            path: format!("/fixture/profiles/{name}").into(),
            name: name.clone(),
            reason: None,
        });
        app.profile_details.insert(name, Ok(demo_profile()));
    }
    for i in app.skills.len()..171 {
        app.skills.push(hsk_sources::skills::SkillRef { name: format!("skill-{i:03}"), description: "Synthetic skill for catalog density review. Check inputs against evidence and record the remaining questions before producing the final report.".into(), path: format!("/fixture/skills/skill-{i:03}/SKILL.md").into() });
    }
    for (source, count) in [
        (Source::Profiles, app.profiles.len()),
        (Source::Skills, app.skills.len()),
    ] {
        app.freshness.insert(
            source,
            Freshness {
                count,
                at: app.now,
                error: None,
            },
        );
    }
}
pub(crate) fn dense_fleet(app: &mut App) {
    app.fleet_cards = false;
    let selected_key = app.visible.get(app.selected).map(|i| i.key.clone());
    let detail = std::mem::take(&mut app.detail);
    let original = app.visible.clone();
    for batch in 1..4 {
        for item in &original {
            let mut item = item.clone();
            item.key = format!("{}-{batch}", item.key);
            item.title = format!("{} / batch {}", item.title, batch + 1);
            item.updated_ms = item.updated_ms.saturating_sub(batch * 1000);
            app.fleet
                .entry(Source::of(item.source))
                .or_default()
                .push(item);
        }
    }
    for (source, items) in app.fleet.clone() {
        app.update(Msg::Snapshot(
            source,
            Snapshot::Fleet(SourceSnapshot {
                items,
                fetched_ms: app.now,
                ..Default::default()
            }),
        ));
    }
    if let Some((key, index)) = selected_key.and_then(|key| {
        app.visible
            .iter()
            .position(|i| i.key == key)
            .map(|index| (key, index))
    }) {
        app.selected = index;
        app.update(Msg::Details(key, detail));
    }
    app.fleet_scroll = 0;
}
pub(crate) fn dag9() -> hsk_plan::DagDraft {
    hsk_plan::DagDraft { nodes: [
        ("scan", vec![]), ("notes", vec![]),
        ("facts", vec!["scan", "notes"]), ("tests", vec!["scan"]), ("style", vec!["notes"]),
        ("draft", vec!["facts"]), ("audit", vec!["facts", "tests"]), ("check", vec!["style"]),
        ("ship", vec!["draft", "audit", "check", "scan"]),
    ].into_iter().map(|(id, deps)| hsk_plan::DraftNode { output_file: None,
                id: id.into(), title: id.into(), prompt: "Inspect the source inputs and collect a concise evidence trail. Keep each claim linked to its source, record any uncertainty, and write the results in the working directory for the next task to review.".into(), depends_on: deps.into_iter().map(str::to_owned).collect(), tools: vec![hsk_types::ToolName::ReadFile, hsk_types::ToolName::Search], suggested_cost: hsk_plan::SuggestedCost::Free }).collect() }
}

pub(crate) fn acceptance_fleet(app: &mut App) {
    let items = [
        (
            "comparison",
            "Compare source notes",
            ItemState::NeedsYou,
            Some("not accepted: generic filler".into()),
            "attempt 1",
        ),
        (
            "uncertain",
            "Judge review",
            ItemState::NeedsYou,
            Some("judge inconclusive: reply not understood".into()),
            "attempt 1",
        ),
        (
            "cooldown",
            "Free route retry",
            ItemState::Blocked,
            Some("cooling down 38s (rate limited)".into()),
            "attempt 2 queued",
        ),
        (
            "atlas",
            "Atlas source summary",
            ItemState::Done,
            None,
            "attempt 1 · accepted",
        ),
        (
            "boreal",
            "Boreal source summary",
            ItemState::Done,
            None,
            "attempt 1 · accepted",
        ),
    ]
    .into_iter()
    .map(
        |(id, title, state, attention, detail)| hsk_sources::FleetItem {
            key: format!("fixture-acceptance:{id}"),
            source: SourceKind::HskTask,
            title: title.into(),
            state,
            detail: detail.into(),
            updated_ms: app.now - 1000,
            attention,
            open_hint: None,
            model_evidence: None,
            parent: None,
            origin: Default::default(),
        },
    )
    .collect::<Vec<_>>();
    app.fleet.clear();
    app.update(Msg::Snapshot(
        Source::Runs,
        Snapshot::Fleet(SourceSnapshot {
            items,
            fetched_ms: app.now,
            ..Default::default()
        }),
    ));
    app.selected = 0;
    if let Some(item) = app.visible.first() {
        let detail = crate::app::Detail {
            accepted: Some(false),
            multiple_models: true,
            facts: [("route", "auto/best-free"), ("served", "model-a, model-b, model-c"), ("turns","3"), ("tokens","842"), ("started","12:04:30"), ("wall","1s"), ("workdir","/fixture/notes")].into_iter().map(|(a,b)|(a.into(),b.into())).collect(),
            checks: [("file_exists",true,vec![]), ("min_bytes",true,vec![]), ("no_placeholders",false,vec!["generic filler".into()])].into_iter().map(|(kind,passed,reasons)|hsk_types::CheckResult{outcome:if passed {hsk_types::AcceptanceOutcome::Passed} else {hsk_types::AcceptanceOutcome::Failed},raw_reply:None,kind:kind.into(),passed,reasons}).collect(),
            activity: "12:04:31  worker done; acceptance failed".into(),
            evidence: "final.md: Key point one from notes-a.md\nDependent tasks require accepted evidence.".into(),
            ..Default::default()
        };
        app.update(Msg::Details(item.key.clone(), detail));
    }
}
