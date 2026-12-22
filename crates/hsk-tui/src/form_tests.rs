//! Exercise exactly the hit targets painted into the terminal.
use super::{Config, app::*, dispatch::Target, pointer::Map, render, snapshot, theme::Depth};
use crossterm::event::{
    KeyCode::{self, *},
    KeyEvent, KeyModifiers as Mod, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::{Terminal, backend::TestBackend};
use unicode_width::UnicodeWidthStr;

fn press(app: &mut App, code: KeyCode) -> Vec<Effect> {
    app.update(Msg::Key(KeyEvent::new(code, Mod::NONE)))
}
fn modified(app: &mut App, code: KeyCode, modifiers: Mod) {
    app.update(Msg::Key(KeyEvent::new(code, modifiers)));
}
fn compose() -> App {
    let mut app = snapshot::demo(Config::default());
    press(&mut app, Char('2'));
    app
}

struct Page {
    hits: Map,
    lines: Vec<String>,
}
fn paint(app: &mut App, w: u16, h: u16) -> Page {
    app.update(Msg::Resize(w, h));
    let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
    let mut hits = Map::default();
    term.draw(|frame| render::paint(frame, app, &mut hits))
        .unwrap();
    let b = term.backend().buffer();
    let lines = (0..h)
        .map(|y| {
            let mut x = 0;
            let mut text = String::new();
            while x < w {
                let symbol = b[(x, y)].symbol();
                text.push_str(symbol);
                x += symbol.width().max(1) as u16;
            }
            text
        })
        .collect();
    Page { hits, lines }
}
impl Page {
    fn position(&self, label: &str) -> MouseEvent {
        for (row, line) in self.lines.iter().enumerate() {
            if let Some(i) = line.find(label) {
                return MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: line[..i].width() as u16,
                    row: row as u16,
                    modifiers: Mod::NONE,
                };
            }
        }
        panic!("Missing {label}\n{}", self.lines.join("\n"))
    }
    fn click(&self, app: &mut App, label: &str) -> Vec<Effect> {
        let msg = self
            .hits
            .event(self.position(label), app)
            .unwrap_or_else(|| panic!("Inactive {label}"));
        app.update(msg)
    }
}
fn click(app: &mut App, label: &str) -> Vec<Effect> {
    paint(app, 120, 36).click(app, label)
}

#[test]
fn compose_stays_actionable_across_height_and_split_breakpoints() {
    let mut app = compose();
    app.theme.ascii = true;
    app.theme.depth = Depth::None;
    for w in [60, 68, 80, 99, 100, 120] {
        for h in [16, 17, 18, 19, 20, 21, 22, 24, 28, 31, 36] {
            let page = paint(&mut app, w, h);
            for label in [
                "Task intent",
                if h == 16 {
                    "Workdir"
                } else {
                    "Working directory"
                },
                "Target",
                "Route",
                "Provider",
                "Judge",
                "Context",
                "Prompt",
                "Models",
                "F7 Preview",
                "Generate ^G",
                "Plan DAG ^D",
                "JSON ^P",
                "Review",
                "F8",
            ] {
                assert!(
                    page.hits.event(page.position(label), &app).is_some(),
                    "{w}x{h} {label}"
                );
            }
            assert!(
                page.lines
                    .iter()
                    .all(|s| s.is_ascii() && s.width() == w as usize)
            );
            let text = page.lines.join("\n");
            assert_eq!(text.contains("Planned DAG"), w >= 100, "{text}");
        }
    }
}

#[test]
fn editor_places_caret_at_click_and_preserves_whole_graphemes() {
    let mut app = compose();
    app.compose.intent = "ab界e\u{301}cd\nxyz".into();
    app.theme.ascii = false;
    click(&mut app, "cd");
    assert!(app.editing);
    press(&mut app, Backspace);
    assert_eq!(app.compose.intent, "ab界cd\nxyz");
    modified(&mut app, Left, Mod::SHIFT);
    assert_eq!(&app.compose.intent[app.compose.selection()], "界");
    press(&mut app, Char('!'));
    assert_eq!(app.compose.intent, "ab!cd\nxyz");
    press(&mut app, Home);
    press(&mut app, Delete);
    press(&mut app, End);
    press(&mut app, Char('.'));
    press(&mut app, Down);
    press(&mut app, Char('?'));
    assert_eq!(app.compose.intent, "b!cd.\nxyz?");
    modified(&mut app, Char('a'), Mod::CONTROL);
    app.update(Msg::Paste("line\r\n2\t3\u{1b}\u{3}".into()));
    assert_eq!(app.compose.intent, "line\n2 3");
    press(&mut app, Tab);
    assert_eq!(app.compose.field, Field::Workdir);
    press(&mut app, Enter);
    modified(&mut app, Char('a'), Mod::CONTROL);
    app.update(Msg::Paste("/project\r\nui".into()));
    assert_eq!(app.compose.workdir, "/project ui");
    modified(&mut app, Char('u'), Mod::CONTROL);
    assert!(app.compose.workdir.is_empty());
    press(&mut app, BackTab);
    assert_eq!(app.compose.field, Field::Intent);
    assert!(!app.quit);
}

#[test]
fn clicking_a_wrapped_scrolled_line_uses_the_visible_offset() {
    let mut app = compose();
    app.compose.intent = format!("{}\nfirst\nsecond\nlast", "x".repeat(133));
    press(&mut app, Enter);
    let page = paint(&mut app, 60, 16);
    page.click(&mut app, "cond");
    press(&mut app, Char('!'));
    assert!(app.compose.intent.ends_with("first\nse!cond\nlast"));
    modified(&mut app, Home, Mod::CONTROL);
    let page = paint(&mut app, 60, 16);
    let mut e = page.position("xxxxx");
    e.row += 1;
    e.column += 2;
    let width = crate::forms::editor_area(&app).width;
    app.update(page.hits.event(e, &app).unwrap());
    assert_eq!(app.compose.position(), usize::from(width - 1 + 2));
}

#[test]
fn target_popup_cancels_picks_or_refuses_a_vanished_profile() {
    let mut app = compose();
    app.compose.provider = "catalog".into();
    click(&mut app, "Leaf worker");
    press(&mut app, Down);
    click(&mut app, "Esc back");
    assert!(app.compose.picker.is_none());
    assert_eq!(app.compose.target, Target::Leaf);
    click(&mut app, "Target");
    click(&mut app, "Hermes / general");
    assert!(matches!(&app.compose.target, Target::Hermes {profile, ..} if profile == "general"));
    assert!(app.compose.provider.is_empty());
    click(&mut app, "Target");
    let page = paint(&mut app, 80, 24);
    app.profiles.retain(|p| p.name != "research");
    page.click(&mut app, "Hermes / research");
    assert!(app.notice.contains("no longer available"));
    assert!(app.compose.picker.is_some());
    press(&mut app, Esc);
    click(&mut app, "Route");
    assert_eq!(app.screen, Screen::Catalogs);
    click(&mut app, "Esc back");
    assert_eq!(app.screen, Screen::Compose);
    assert_eq!(app.compose.field, Field::Route);
}

#[test]
fn context_inspection_is_separate_from_attaching() {
    let mut app = compose();
    app.theme.ascii = true;
    click(&mut app, "Context 2");
    assert_eq!(app.compose.field, Field::Query);
    click(&mut app, "Kernel design notes");
    assert!(app.compose.hits[0].checked);
    click(&mut app, "F7 Inspect");
    assert!(app.compose.expanded);
    let page = paint(&mut app, 80, 24);
    page.position("Typed events are the evidence trail.");
    page.click(&mut app, "F7 Back");
    app.compose.preview_open = true;
    app.compose.preview = Some("obsolete".into());
    click(&mut app, "[x] Kernel");
    assert!(!app.compose.hits[0].checked);
    assert!(app.compose.preview.is_none() && !app.compose.preview_open);
    let page = paint(&mut app, 120, 36);
    let mut name = page.position("[x] review");
    name.column += 4;
    app.update(page.hits.event(name, &app).unwrap());
    assert!(app.compose.skills.contains("review"));
    assert_eq!(app.compose.field, Field::Skills);
    paint(&mut app, 80, 24).position("Check claims against evidence");
    press(&mut app, Char(' '));
    assert!(app.compose.skills.is_empty());
    modified(&mut app, F(6), Mod::SHIFT);
    assert_eq!(app.compose.field, Field::Intent);
}

#[test]
fn dag_edits_stay_on_the_chosen_node_and_discard_requires_confirmation() {
    let mut app = compose();
    let intent = app.compose.intent.clone();
    click(&mut app, "summarise");
    assert_eq!((app.compose.node, app.compose.field), (1, Field::Prompt));
    click(&mut app, "verified findings");
    modified(&mut app, Char('a'), Mod::CONTROL);
    app.update(Msg::Paste("Compare both sources.".into()));
    click(&mut app, "Next >");
    assert_eq!(app.compose.node, 2);
    assert_eq!(
        app.compose.value(Field::Prompt),
        "Extract supporting references."
    );
    click(&mut app, "< Prev");
    assert_eq!(app.compose.value(Field::Prompt), "Compare both sources.");
    click(&mut app, "F8 Use intent");
    assert!(app.confirmation.is_some());
    let page = paint(&mut app, 120, 36);
    assert!(
        page.hits
            .event(page.position("Review & run"), &app)
            .is_none()
    );
    page.click(&mut app, "Esc close");
    assert!(app.compose.draft.is_some());
    press(&mut app, F(8));
    assert!(press(&mut app, Enter).is_empty());
    assert!(app.compose.draft.is_none() && app.compose.generated.is_empty());
    assert_eq!(app.compose.intent, intent);
    assert!(app.compose.hits[0].checked && app.compose.skills.contains("review"));
}

#[test]
fn validation_before_review_and_no_pointer_or_paste_approval() {
    let mut app = compose();
    app.compose.draft = None;
    app.compose.intent.clear();
    assert!(click(&mut app, "Review & run").is_empty());
    assert_eq!(app.compose.field, Field::Intent);
    assert!(app.editing && app.notice.contains("Describe"));
    app.update(Msg::Paste("Inspect tests".into()));
    app.compose.workdir.clear();
    assert!(click(&mut app, "JSON ^P").is_empty());
    assert_eq!(app.compose.field, Field::Workdir);
    app.update(Msg::Paste("/fixture/project".into()));
    let effects = click(&mut app, "Review & run");
    assert!(matches!(
        &effects[..],
        [Effect::Prepare {
            purpose: PreparePurpose::Confirm { .. },
            ..
        }]
    ));
    assert!(
        click(&mut app, "Cancel Esc")
            .iter()
            .any(|e| matches!(e, Effect::CancelModel))
    );
    app.config.prompt_route = "reasoner/pro".into();
    assert!(click(&mut app, "Generate ^G").is_empty());
    let page = paint(&mut app, 80, 24);
    page.position("Type yes");
    assert!(app.update(Msg::Paste("yes\n".into())).is_empty());
    assert!(app.confirmation.as_ref().unwrap().typed.is_empty());
    assert!(
        page.hits
            .event(page.position("Enter SEND REQUEST"), &app)
            .is_none()
    );
    assert!(press(&mut app, Enter).is_empty());
    assert!(app.confirmation.is_some());
    press(&mut app, Esc);
    assert!(app.paid_approvals.is_empty());
}

#[test]
fn stale_targets_never_open_a_different_run_and_modals_block_clicks() {
    let mut app = compose();
    click(&mut app, "4 Runs");
    let page = paint(&mut app, 80, 24);
    let tasks = page.position("Enter tasks");
    assert!(
        page.hits
            .event(
                MouseEvent {
                    kind: MouseEventKind::Up(MouseButton::Left),
                    ..tasks
                },
                &app
            )
            .is_none()
    );
    press(&mut app, Down);
    assert!(page.click(&mut app, "Enter tasks").is_empty());
    assert_eq!(app.screen, Screen::Runs);
    page.click(&mut app, "review-api");
    assert_eq!(app.selected_id().as_deref(), Some("review-api"));
    press(&mut app, Char('?'));
    assert!(page.hits.event(tasks, &app).is_none());
    let help = paint(&mut app, 80, 24);
    assert!(help.hits.event(tasks, &app).is_none());
    help.click(&mut app, "Esc close");
    assert!(!app.help);
    app.update(Msg::Resize(60, 16));
    assert!(page.hits.event(tasks, &app).is_none());
}

#[test]
fn card_controls_preserve_selection_and_support_wheel_and_paste() {
    let mut app = snapshot::demo(Config::default());
    let id = app.selected_id();
    click(&mut app, "F3 rows");
    assert!(!app.fleet_cards);
    click(&mut app, "F3 cards");
    assert!(app.fleet_cards);
    assert_eq!(id, app.selected_id());
    let page = paint(&mut app, 80, 24);
    let wheel = MouseEvent {
        kind: MouseEventKind::ScrollDown,
        ..page.position("F3 rows")
    };
    app.update(page.hits.event(wheel, &app).unwrap());
    assert_ne!(id, app.selected_id());
    press(&mut app, Char('/'));
    app.update(Msg::Paste("contract".into()));
    assert_eq!(app.visible.len(), 1);
    press(&mut app, Esc);
    click(&mut app, "5 Needs");
    let page = paint(&mut app, 80, 24);
    let title = page.position("Review vendor contract summary");
    let reason = page.position("needs approval");
    assert_eq!(title.row + 1, reason.row);
    app.update(page.hits.event(reason, &app).unwrap());
    assert_eq!(app.selected_id(), app.needs_key);
    page.click(&mut app, "Sources checked");
    assert!(app.source_status);
}

#[test]
fn task_route_follows_the_selected_dag_tier_and_hermes_override() {
    use crate::config::RouteSetting;
    let mut app = compose();
    app.compose.route = "experimental".into();
    app.compose.draft.as_mut().unwrap().nodes[1].suggested_cost = hsk_plan::SuggestedCost::Local;
    app.compose.node = 1;
    let page = paint(&mut app, 80, 24);
    page.position("Local tasks");
    page.click(&mut app, "qwythos-9b");
    assert_eq!(app.route_setting, Some(RouteSetting::Local));
    press(&mut app, Esc);
    click(&mut app, "Target");
    click(&mut app, "Hermes / general");
    let page = paint(&mut app, 80, 24);
    page.position("Profile default");
    page.click(&mut app, "auto/best-free");
    assert_eq!(app.route_setting, Some(RouteSetting::Local));
    app.update(Msg::RouteSaved(
        RouteSetting::Local,
        "qwythos-9b".into(),
        Ok(()),
    ));
    assert_eq!(app.compose.provider, "catalog");
    assert_eq!(app.compose.route, "experimental");
    let page = paint(&mut app, 80, 24);
    page.position("qwythos-9b");
    page.click(&mut app, "catalog");
    assert!(app.compose.provider.is_empty());
    assert!(app.profile_route().is_some());
}

#[test]
fn settings_stay_reachable_while_a_long_custom_prompt_scrolls() {
    let mut app = compose();
    app.compose.draft = None;
    app.compose.generated = (0..100).map(|i| format!("prompt line {i}\n")).collect();
    let page = paint(&mut app, 120, 36);
    page.position("Run settings");
    let at = page.position("prompt line 0");
    let scroll = MouseEvent {
        kind: MouseEventKind::ScrollDown,
        ..at
    };
    app.update(page.hits.event(scroll, &app).unwrap());
    let page = paint(&mut app, 120, 36);
    assert!(page.lines[at.row as usize].contains("prompt line 3"));
    page.click(&mut app, "2 attachments");
    assert_eq!(app.compose.field, Field::Query);
    assert_eq!(app.compose.scroll, 0);
    let page = paint(&mut app, 120, 36);
    page.click(&mut app, "Project");
    assert!(app.editing && app.compose.field == Field::Workdir);
}

#[test]
fn optional_form_examples_use_only_synthetic_state() {
    // Same opt-in export as renders_for_report. Keep normal test runs in memory.
    let dir = std::env::var_os("HSK_TUI_RENDER_DIR").map(std::path::PathBuf::from);
    let mut app = compose();
    app.theme.depth = Depth::True;
    app.theme.ascii = false;
    let capture = |app: &mut App, name: &str, label: &str| {
        for (w, h) in [(60, 16), (80, 24), (120, 36)] {
            app.update(Msg::Resize(w, h));
            let b = snapshot::buffer(app, w, h).unwrap();
            let text: String = b.content.iter().map(|c| c.symbol()).collect();
            assert!(text.contains(label), "{w}x{h} missing {label}");
            if let Some(dir) = &dir {
                std::fs::create_dir_all(dir).unwrap();
                std::fs::write(
                    dir.join(format!("form-{name}-{w}x{h}.html")),
                    snapshot::html(&b, &app.theme),
                )
                .unwrap();
            }
        }
    };
    app.focus_field(Field::Models, false);
    capture(&mut app, "models", "Paid tasks");
    app.focus_field(Field::Snippets, false);
    capture(&mut app, "context", "Kernel design");
    app.focus_field(Field::Prompt, true);
    capture(&mut app, "prompt", "collect evidence");
    app.focus_field(Field::Target, false);
    press(&mut app, Enter);
    press(&mut app, Down);
    capture(&mut app, "target", "Hermes / general");
    press(&mut app, Esc);
    press(&mut app, F(8));
    capture(&mut app, "confirm", "USE INTENT");
    press(&mut app, Enter);
    app.compose.intent.clear();
    capture(&mut app, "start", "What should the swarm do?");
}

#[test]
fn model_defaults_are_explicit_and_do_not_silently_override_a_profile() {
    use crate::config::RouteSetting;
    let mut app = compose();
    click(&mut app, "Target");
    click(&mut app, "Hermes / general");
    click(&mut app, "Models");
    assert_eq!(app.compose.field, Field::Models);
    for (i, (setting, role, _)) in crate::forms::ROLES.iter().enumerate() {
        let page = paint(&mut app, 60, 16);
        assert!(page.click(&mut app, role).is_empty());
        assert_eq!(app.screen, Screen::Catalogs);
        assert_eq!(app.route_setting, Some(*setting));
        assert_eq!(app.compose.cursor, i);
        assert!(press(&mut app, Esc).is_empty());
        assert_eq!(app.screen, Screen::Compose);
    }
    press(&mut app, Home);
    press(&mut app, Down);
    press(&mut app, Enter);
    assert_eq!(app.route_setting, Some(RouteSetting::Prompt));
    let effects = click(&mut app, "Enter save route");
    assert!(matches!(
        effects.as_slice(),
        [Effect::SaveRoute {
            setting: RouteSetting::Prompt,
            ..
        }]
    ));
    app.update(Msg::RouteSaved(
        RouteSetting::Prompt,
        "qwythos-9b".into(),
        Ok(()),
    ));
    assert_eq!(app.config.prompt_route, "qwythos-9b");
    assert_eq!(app.config.plan_route, "auto/best-free");
    app.update(Msg::RouteSaved(
        RouteSetting::Local,
        "reasoner/pro".into(),
        Ok(()),
    ));
    assert!(app.compose.provider.is_empty());
    assert_eq!(app.profile_route().unwrap().model, "auto/best-free");
    press(&mut app, F(6));
    assert_eq!(app.compose.field, Field::Intent);
}

#[test]
fn compose_shows_editable_requirements_and_check_scope_on_small_frames() {
    let mut app = compose();
    app.theme.ascii = true;
    app.compose.draft = None;
    app.compose.intent.clear();
    app.compose.generated.clear();
    let start = paint(&mut app, 60, 16);
    start.position("Required sections: Evidence, Risks");
    app.compose.intent = "Private scoring notes and token=synthetic-only".into();
    app.compose.generated = "## Goal\nChoose a rollback strategy\n## Output file\nreport.md\n## Acceptance check\nRequired sections: Evidence, Rollback".into();
    app.config.judge_route.clear();
    press(&mut app, F(7));
    for (width, height) in [(60, 16), (80, 24), (120, 36)] {
        let page = paint(&mut app, width, height);
        page.position("Decision  Choose a rollback strategy");
        page.position("Sections  Evidence, Rollback");
        page.position("File + headings + section text");
        page.position("No fact review");
        assert!(!page.lines.join("\n").contains("synthetic-only"));
    }
    let page = paint(&mut app, 60, 16);
    page.click(&mut app, "Sections  Evidence");
    assert_eq!(app.compose.field, Field::Prompt);
    assert!(app.editing && !app.compose.expanded);
    assert!(app.compose.generated[app.compose.position()..].starts_with("Evidence, Rollback"));
    press(&mut app, Char('X'));
    paint(&mut app, 60, 16).position("Required sections: XEvidence, Rollback");
    press(&mut app, Esc);
    press(&mut app, F(7));
    let page = paint(&mut app, 60, 16);
    page.click(&mut app, "Decision  Choose");
    assert!(app.editing && app.compose.generated[app.compose.position()..].starts_with("Choose"));
}

#[test]
fn compose_dag_preview_tracks_selected_output_and_terminal_judge() {
    let mut app = compose();
    app.config.judge_route = "private-review-route".into();
    let draft = app.compose.draft.as_mut().unwrap();
    for node in &mut draft.nodes {
        node.prompt = "Decision: What changed?\nRequired sections: Evidence, Risks".into();
        node.output_file = Some("report.md".into());
    }
    draft.nodes[0].output_file = Some("worker.rs".into());
    press(&mut app, F(7));
    let first = paint(&mut app, 60, 16);
    first.position("Sections need Markdown output");
    first.position("No fact review");
    for _ in 0..3 {
        press(&mut app, Right);
    }
    let last = paint(&mut app, 60, 16);
    last.position("Sections  Evidence, Risks");
    last.position("File + headings + section text");
    last.position("Model judge requested");
    assert!(!last.lines.join("\n").contains("private-review-route"));
    last.click(&mut app, "Sections  Evidence");
    assert_eq!((app.compose.node, app.compose.field), (3, Field::Prompt));
}
