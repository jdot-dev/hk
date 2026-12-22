//! End-to-end state transitions against synthetic fixtures and real terminal cells.
use super::{Config, app::*, runtime, snapshot};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hsk_sources::{FleetItem, ItemState, SourceKind, SourceSnapshot};
use unicode_width::UnicodeWidthStr;

fn key(app: &mut App, code: KeyCode) -> Vec<Effect> {
    app.update(Msg::Key(KeyEvent::new(code, KeyModifiers::NONE)))
}

fn type_text(app: &mut App, text: &str) {
    for c in text.chars() {
        key(app, KeyCode::Char(c));
    }
}

fn frame(app: &mut App, w: u16, h: u16) -> String {
    app.update(Msg::Resize(w, h));
    runtime::text_frame(app, w, h).unwrap()
}

#[test]
fn run_history_fits_at_breakpoints_and_has_distinct_verdicts() {
    let mut app = snapshot::demo(Config::default());
    app.host = "hostname-longer-than-the-header".into();
    type_text(&mut app, "4");
    for w in [
        60, 61, 68, 75, 76, 79, 80, 89, 90, 97, 98, 99, 100, 107, 108, 120, 160,
    ] {
        let body = frame(&mut app, w, 16);
        let lines: Vec<_> = body.lines().collect();
        assert_eq!(lines.len(), 16);
        assert!(
            lines.iter().all(|line| line.width() <= w as usize),
            "{body}"
        );
        assert!(
            lines[0].contains("5 Needs 1") || lines[0].contains("5 Needs you 1"),
            "{body}"
        );
        for word in ["RUN ", "STATE", "PROGRESS", "ELAPSED"] {
            assert!(lines[6].contains(word), "{body}");
        }
        for (i, (title, state, progress)) in [
            ("research", "running", "1/4"),
            ("nightly-tidy", "done", "12/12"),
            ("review-api", "review", "7/7"),
            ("index-docs", "failed", "5/5"),
        ]
        .iter()
        .enumerate()
        {
            let line = lines[7 + i];
            assert!(
                line.contains(title) && line.contains(state) && line.contains(progress),
                "{body}"
            );
            assert_eq!(line.width(), usize::from(w) - 1, "{body}");
        }
        assert!(
            body.contains("4 tasks   1 running   2 blocked   1 done"),
            "{body}"
        );
        assert!(lines[15].contains("? help"), "{body}");
    }
    let wide = frame(&mut app, 120, 36);
    assert!(
        wide.contains("1 rejected") && wide.contains("1 timed out"),
        "{wide}"
    );
    app.runs[0].title = "型の整理  research".into();
    let b = frame(&mut app, 80, 24);
    assert!(
        b.contains("型の整理  research") && b.contains("4m 31s"),
        "{b}"
    );
}

#[test]
fn monochrome_selection_and_long_search_tail_are_visible() {
    let mut app = snapshot::demo(Config::default());
    app.theme.ascii = true;
    type_text(&mut app, "4");
    let body = frame(&mut app, 60, 16);
    assert!(
        body.contains("> research") && body.contains("| nightly-tidy"),
        "{body}"
    );
    for ascii in [true, false] {
        app.theme.ascii = ascii;
        for screen in ["1", "3", "4"] {
            type_text(&mut app, &format!("{screen}/{}end", "型".repeat(60)));
            let body = frame(&mut app, 60, 16);
            assert!(body.contains("end_"), "{screen}: {body}");
            assert!(body.lines().all(|l| l.width() <= 60));
            key(&mut app, KeyCode::Esc);
        }
    }
}

#[test]
fn run_search_survives_refresh_and_does_not_edit_hidden_lists() {
    let mut app = snapshot::demo(Config::default());
    app.filter = "kernel".into();
    app.catalog_query = "foo".into();
    app.refilter();
    let previous = app.visible[0].key.clone();
    type_text(&mut app, "4/ReViEw");
    assert_eq!(app.run_indices.len(), 1);
    assert_eq!(app.run_at(0).unwrap().title, "review-api");
    key(&mut app, KeyCode::Esc);
    assert_eq!(app.run_at(app.run_selected).unwrap().title, "review-api");
    type_text(&mut app, "/ReViEw");
    let b = frame(&mut app, 80, 24);
    assert!(b.contains("/ ReViEw_") && b.contains("Enter apply"), "{b}");
    let mut rows = app.runs.clone();
    rows.reverse();
    app.update(Msg::Runs(rows));
    assert_eq!(app.run_at(0).unwrap().title, "review-api");
    app.update(Msg::Key(KeyEvent::new(
        KeyCode::Char('u'),
        KeyModifiers::CONTROL,
    )));
    assert_eq!(app.run_indices.len(), 4);
    type_text(&mut app, "missing");
    key(&mut app, KeyCode::Enter);
    assert!(frame(&mut app, 60, 16).contains("No matching runs"));
    assert!(key(&mut app, KeyCode::Enter).is_empty());
    assert!(app.screen == Screen::Runs);
    key(&mut app, KeyCode::Esc);
    assert_eq!(app.run_indices.len(), 4);
    assert_eq!(app.filter, "kernel");
    assert_eq!(app.catalog_query, "foo");
    assert_eq!(app.visible[0].key, previous);
    type_text(&mut app, "/FAILED");
    assert_eq!(app.run_at(0).unwrap().title, "index-docs");
}

#[test]
fn open_only_exact_run_and_restore_prior_fleet_even_for_old_results() {
    let mut app = snapshot::demo(Config::default());
    let mut run = app.runs[1].clone();
    run.key = "runs:/fixture/a".into();
    run.dir = "/fixture/a".into();
    run.title = "2026-12-20T17:08:22.577Z-821571".into();
    app.update(Msg::Runs(vec![run]));
    let item = |key: &str, parent: Option<&str>| FleetItem {
        key: key.into(),
        parent: parent.map(str::to_owned),
        title: "sample".into(),
        detail: "".into(),
        state: ItemState::Done,
        updated_ms: 1,
        source: if parent.is_some() {
            SourceKind::HskTask
        } else {
            SourceKind::HskRun
        },
        attention: None,
        open_hint: None,
        model_evidence: None,
        origin: Default::default(),
    };
    app.update(Msg::Snapshot(
        Source::Runs,
        Snapshot::Fleet(SourceSnapshot {
            items: vec![
                item("runs:/fixture/a", None),
                item("runs:/fixture/a:task:one", Some("runs:/fixture/a")),
                item("runs:/fixture/ab", None),
                item("runs:/fixture/ab:task:two", Some("runs:/fixture/ab")),
            ],
            fetched_ms: app.now,
            ..Default::default()
        }),
    ));
    assert!(!app.visible.iter().any(|i| i.title == "sample"));
    app.group = Some(Source::Tmux);
    app.filter = "kernel".into();
    app.refilter();
    let original = app.visible[0].key.clone();
    type_text(&mut app, "4");
    assert!(frame(&mut app, 80, 24).contains("a / 2026-12-20"));
    key(&mut app, KeyCode::Enter);
    assert_eq!(app.visible.len(), 2);
    assert!(app.visible.iter().all(|i| !i.key.contains("/ab")));
    let screen = frame(&mut app, 60, 16);
    assert!(
        screen.contains("Runs / a") && screen.contains("Esc runs"),
        "{screen}"
    );
    type_text(&mut app, "/one");
    key(&mut app, KeyCode::Enter);
    assert_eq!(app.visible.len(), 1);
    key(&mut app, KeyCode::Esc);
    assert_eq!(app.visible.len(), 2);
    key(&mut app, KeyCode::Esc);
    assert!(app.screen == Screen::Runs);
    assert_eq!(app.group, Some(Source::Tmux));
    assert_eq!(app.filter, "kernel");
    assert_eq!(app.visible[app.selected].key, original);
    key(&mut app, KeyCode::Enter);
    type_text(&mut app, "1");
    assert!(app.run_focus.is_none());
    assert_eq!(app.filter, "kernel");
}

#[test]
fn page_keys_keep_the_correct_row_visible_through_resize_and_refresh() {
    let mut app = snapshot::demo(Config::default());
    let rows = (0..31)
        .map(|i| RunRow {
            key: format!("runs:{i}"),
            title: format!("batch-{i:02}"),
            ..app.runs[0].clone()
        })
        .collect::<Vec<_>>();
    app.update(Msg::Runs(rows.clone()));
    type_text(&mut app, "4");
    app.update(Msg::Resize(60, 16));
    key(&mut app, KeyCode::PageDown);
    assert_eq!(app.run_selected, 4);
    assert!(frame(&mut app, 60, 16).contains("▌ batch-04"));
    key(&mut app, KeyCode::End);
    assert!(frame(&mut app, 80, 24).contains("▌ batch-30"));
    app.update(Msg::Runs(rows[3..].to_vec()));
    assert_eq!(app.run_selected, 27);
    assert!(frame(&mut app, 60, 16).contains("▌ batch-30"));
    key(&mut app, KeyCode::PageUp);
    assert!(frame(&mut app, 60, 16).contains("▌ batch-26"));
    key(&mut app, KeyCode::Home);
    assert_eq!((app.run_selected, app.run_scroll), (0, 0));
    type_text(&mut app, "1");
    key(&mut app, KeyCode::End);
    assert_eq!(app.selected, app.visible.len() - 1);
    assert!(frame(&mut app, 60, 16).contains("▌"));
    key(&mut app, KeyCode::Home);
    assert_eq!(app.selected, 0);
}

#[test]
fn only_live_runs_offer_cancellation_and_refresh_rechecks_before_signalling() {
    let mut app = snapshot::demo(Config::default());
    type_text(&mut app, "4");
    key(&mut app, KeyCode::Down);
    assert!(!frame(&mut app, 120, 36).contains("c cancel"));
    type_text(&mut app, "c");
    assert!(app.confirmation.is_none());
    key(&mut app, KeyCode::Up);
    assert!(frame(&mut app, 120, 36).contains("c cancel"));
    type_text(&mut app, "c");
    assert!(frame(&mut app, 60, 16).contains("SEND SIGTERM"));
    key(&mut app, KeyCode::Esc);
    assert!(app.confirmation.is_none());
    type_text(&mut app, "c");
    assert!(
        matches!(key(&mut app,KeyCode::Enter).as_slice(),[Effect::CancelRun(dir)] if dir==&app.runs[0].dir)
    );
    type_text(&mut app, "c");
    let mut rows = app.runs.clone();
    rows[0].counts.finished = true;
    app.update(Msg::Runs(rows));
    assert!(key(&mut app, KeyCode::Enter).is_empty());
    assert!(app.notice.contains("No signal sent"));
}

#[test]
fn overlays_scroll_at_minimum_height_and_keep_actions_pinned() {
    let mut app = snapshot::demo(Config::default());
    app.update(Msg::Resize(60, 16));
    type_text(&mut app, "?");
    let top = frame(&mut app, 60, 16);
    assert!(top.contains("PgUp/Dn") && top.contains("1 Fleet"), "{top}");
    let footer = top.lines().last().unwrap();
    assert!(
        footer.contains("Esc close")
            && !footer.contains("q quit")
            && !footer.contains("Enter open"),
        "{top}"
    );
    let selection = app.selected;
    key(&mut app, KeyCode::PageDown);
    assert!(app.overlay_scroll > 0);
    key(&mut app, KeyCode::End);
    let end = frame(&mut app, 60, 16);
    assert!(end.contains("Hermes sandbox"), "{end}");
    assert_eq!(selection, app.selected);
    key(&mut app, KeyCode::Home);
    assert_eq!(frame(&mut app, 60, 16), top);
    key(&mut app, KeyCode::Esc);
    type_text(&mut app, "s");
    assert!(frame(&mut app, 60, 16).contains("paid approvals"));
    key(&mut app, KeyCode::End);
    assert!(app.overlay_scroll > 0);
    key(&mut app, KeyCode::Esc);
    assert_eq!(app.overlay_scroll, 0);
    app.confirmation = Some(Confirmation {
        text: format!("{}last line", "long route [paid]\n".repeat(40)),
        typed: String::new(),
        needs_yes: true,
        action: ConfirmAction::Request(Box::new(Effect::Refresh)),
    });
    let prompt = frame(&mut app, 60, 16);
    assert!(
        prompt.contains("Enter SEND REQUEST") && prompt.contains("Type yes > _"),
        "{prompt}"
    );
    key(&mut app, KeyCode::End);
    type_text(&mut app, "ye");
    let end = frame(&mut app, 60, 16);
    assert!(
        end.contains("last line") && end.contains("Type yes > ye_"),
        "{end}"
    );
    assert!(key(&mut app, KeyCode::Enter).is_empty());
    assert!(app.confirmation.is_some());
    key(&mut app, KeyCode::Esc);
    assert!(app.confirmation.is_none());
}

#[test]
fn search_mode_keeps_the_empty_query_visible_and_hides_unavailable_shortcuts() {
    let mut app = snapshot::demo(Config::default());
    type_text(&mut app, "3/missing");
    let b = frame(&mut app, 60, 16);
    assert!(b.contains("missing_") && b.contains("Esc clear"), "{b}");
    assert!(!b.contains("q quit"), "{b}");
    key(&mut app, KeyCode::Esc);
    assert!(app.catalog_query.is_empty());
    type_text(&mut app, "2");
    let b = frame(&mut app, 120, 36);
    assert!(b.contains("^C quit") && !b.contains("q quit"), "{b}");
}

#[test]
fn compose_and_catalog_hints_match_the_selected_action() {
    let mut app = snapshot::demo(Config::default());
    type_text(&mut app, "2");
    app.compose.intent.clear();
    key(&mut app, KeyCode::Enter);
    // 43 cells would fill the entire value column. The cursor needs one more.
    type_text(&mut app, &format!("{}Y", "x".repeat(42)));
    let editing = frame(&mut app, 60, 16);
    assert!(
        editing.contains('Y') && editing.contains("Enter newline"),
        "{editing}"
    );
    key(&mut app, KeyCode::Tab);
    key(&mut app, KeyCode::Enter);
    let workdir = frame(&mut app, 80, 24);
    assert!(
        workdir.contains("Enter done") && !workdir.contains("newline"),
        "{workdir}"
    );
    key(&mut app, KeyCode::Esc);
    for hint in [
        "pick target",
        "pick route",
        "pick route",
        "pick judge",
        "^R retrieve",
        "^R retrieve",
        "Space toggle",
        "Space toggle",
        "Left/Right node",
    ] {
        key(&mut app, KeyCode::Tab);
        let text = frame(&mut app, 120, 36);
        assert!(
            text.lines().last().unwrap().contains(hint),
            "{hint}: {text}"
        );
    }
    app.compose.busy = Some((12, "generating prompt"));
    let busy = frame(&mut app, 80, 24);
    assert!(
        busy.contains("Esc cancel") && !busy.contains("^X send"),
        "{busy}"
    );
    key(&mut app, KeyCode::Esc);
    type_text(&mut app, "3");
    for hint in ["Enter choose", "Enter toggle", "Space toggle"] {
        key(&mut app, KeyCode::Tab);
        let text = frame(&mut app, 120, 36);
        assert!(
            text.contains(hint) && !text.contains("p probe"),
            "{hint}: {text}"
        );
    }
}
