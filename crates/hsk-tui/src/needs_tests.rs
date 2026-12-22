//! Synthetic regressions for the Needs you screen: selection, ordering, coverage, safety.
use crate::{
    Config,
    app::*,
    needs::{NO_REASON, NeedsView, Observation, ROW_LIMIT, TEXT_LIMIT, sanitize},
    runtime::{self, StartScreen},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hsk_sources::{FleetItem, ItemState, SourceKind, SourceSnapshot};
use std::{fs, path::PathBuf, sync::Arc};

/// Fixed epoch milliseconds; earlier than any fixture file mtime so age limits never hide rows.
const NOW: u64 = 1_700_000_000_000;
const HOUR: u64 = 3_600_000;

struct FixedClock(u64);
impl runtime::Clock for FixedClock {
    fn now(&self) -> u64 {
        self.0
    }
}

fn item(
    source: SourceKind,
    key: &str,
    state: ItemState,
    updated_ms: u64,
    attention: Option<&str>,
) -> FleetItem {
    FleetItem {
        model_evidence: None,
        origin: Default::default(),
        key: key.into(),
        source,
        title: format!("title {key}"),
        state,
        detail: String::new(),
        updated_ms,
        attention: attention.map(str::to_owned),
        open_hint: None,
        parent: None,
    }
}
fn task(key: &str, parent: &str, state: ItemState, at: u64, attention: Option<&str>) -> FleetItem {
    FleetItem {
        parent: Some(parent.into()),
        ..item(SourceKind::HskTask, key, state, at, attention)
    }
}
fn app(enabled: &[&str]) -> App {
    let config = Config {
        enabled_sources: enabled.iter().map(|s| (*s).to_owned()).collect(),
        ..Default::default()
    };
    App::new(config, PathBuf::from("/fixture"), NOW)
}
fn feed(app: &mut App, source: Source, items: Vec<FleetItem>, skipped: u32) {
    app.update(Msg::Snapshot(
        source,
        Snapshot::Fleet(SourceSnapshot {
            items,
            skipped,
            error: None,
            fetched_ms: NOW,
        }),
    ));
}
fn fail(app: &mut App, source: Source, error: &str) {
    app.update(Msg::Snapshot(
        source,
        Snapshot::Fleet(SourceSnapshot {
            error: Some(error.into()),
            fetched_ms: NOW,
            ..Default::default()
        }),
    ));
}
fn press(app: &mut App, code: KeyCode) -> Vec<Effect> {
    app.update(Msg::Key(KeyEvent::new(code, KeyModifiers::NONE)))
}
fn keys(view: &NeedsView) -> Vec<&str> {
    view.needs.iter().map(|n| n.key.as_str()).collect()
}

/// Every non-review state the readers emit today, several carrying `attention` notes.
fn noisy_fleet(app: &mut App) {
    let run = "runs:/fixture/run";
    feed(
        app,
        Source::Runs,
        vec![
            item(
                SourceKind::HskRun,
                run,
                ItemState::Failed,
                NOW - HOUR,
                Some("supervisor died"),
            ),
            item(
                SourceKind::HskRun,
                "runs:/fixture/never",
                ItemState::Failed,
                NOW - HOUR,
                Some("did not start"),
            ),
            task(
                "runs:/fixture/run:task:review",
                run,
                ItemState::NeedsYou,
                NOW - 2 * HOUR,
                Some("not accepted: missing citation"),
            ),
            task(
                "runs:/fixture/run:task:deps",
                run,
                ItemState::Blocked,
                NOW - HOUR,
                Some("waiting on dependencies"),
            ),
            task(
                "runs:/fixture/run:task:cool",
                run,
                ItemState::Blocked,
                NOW - HOUR,
                Some("cooling down 30s (rate limited)"),
            ),
            task(
                "runs:/fixture/run:task:crash",
                run,
                ItemState::Failed,
                NOW - HOUR,
                None,
            ),
            task(
                "runs:/fixture/run:task:busy",
                run,
                ItemState::Running,
                NOW - HOUR,
                None,
            ),
        ],
        0,
    );
    feed(
        app,
        Source::Kanban,
        vec![
            item(
                SourceKind::Kanban,
                "kanban:default:r1",
                ItemState::NeedsYou,
                NOW - 3 * HOUR,
                Some("review required"),
            ),
            item(
                SourceKind::Kanban,
                "kanban:default:b1",
                ItemState::Blocked,
                NOW - HOUR,
                Some("blocked"),
            ),
            item(
                SourceKind::Kanban,
                "kanban:default:b2",
                ItemState::Blocked,
                NOW - HOUR,
                Some("boom"),
            ),
            item(
                SourceKind::Kanban,
                "kanban:default:w1",
                ItemState::Waiting,
                NOW - HOUR,
                None,
            ),
        ],
        0,
    );
    feed(
        app,
        Source::Tmux,
        vec![item(
            SourceKind::Tmux,
            "tmux:dev:0.0",
            ItemState::Idle,
            NOW - 9 * HOUR,
            None,
        )],
        0,
    );
    feed(
        app,
        Source::Dags,
        vec![
            item(
                SourceKind::OmhDag,
                "omh_dag:/d",
                ItemState::Blocked,
                NOW - HOUR,
                Some("blocked DAG"),
            ),
            item(
                SourceKind::OmhDag,
                "omh_dag:/d:node:a",
                ItemState::Blocked,
                NOW - HOUR,
                Some("blocked on dependency or attempt"),
            ),
            item(
                SourceKind::OmhDag,
                "omh_dag:/d:node:b",
                ItemState::Unknown,
                NOW - HOUR,
                Some("odd outcome"),
            ),
        ],
        0,
    );
    feed(
        app,
        Source::Hermes,
        vec![item(
            SourceKind::Hermes,
            "cron:nightly",
            ItemState::Failed,
            NOW - HOUR,
            Some("disk full"),
        )],
        0,
    );
    feed(
        app,
        Source::Codex,
        vec![item(
            SourceKind::Codex,
            "codex:s",
            ItemState::Idle,
            NOW - HOUR,
            None,
        )],
        0,
    );
}
const ALL_FLEET: [&str; 10] = [
    "runs", "tmux", "kanban", "codex", "claude", "hermes", "omp", "dags", "cron", "local_ai",
];

#[test]
fn reviews_blocked_cards_and_failed_cron_are_actionable_but_cooldowns_and_idle_are_not() {
    let mut a = app(&ALL_FLEET);
    noisy_fleet(&mut a);
    feed(&mut a, Source::Claude, vec![], 0);
    feed(&mut a, Source::Omp, vec![], 0);
    feed(
        &mut a,
        Source::Cron,
        vec![
            item(
                SourceKind::Cron,
                "cron:failed",
                ItemState::Failed,
                NOW - 8 * HOUR,
                Some("job failed"),
            ),
            item(
                SourceKind::Cron,
                "cron:recovered",
                ItemState::Waiting,
                NOW,
                Some("historical error"),
            ),
        ],
        0,
    );
    feed(
        &mut a,
        Source::LocalAi,
        vec![item(
            SourceKind::LocalAi,
            "local_ai:ready",
            ItemState::Running,
            NOW,
            Some("GPU busy"),
        )],
        0,
    );
    let view = a.needs_view();
    assert_eq!(
        keys(&view),
        [
            "kanban:default:b1",
            "kanban:default:b2",
            "runs:/fixture/run:task:review",
            "kanban:default:r1",
            "cron:failed"
        ]
    );
    assert_eq!(view.needs[4].reason, "job failed");
    assert_eq!(view.needs[3].reason, "review required");
    assert_eq!(view.needs[2].reason, "not accepted: missing citation");
    assert_eq!(view.needs[0].reason, "blocked");
    assert_eq!(view.needs[1].reason, "boom");
    assert!(view.needs.iter().all(|n| n.explicit_reason && !n.stale));
    assert!(view.complete());
    let report = view.report(NOW);
    for noise in [
        "supervisor died",
        "did not start",
        "waiting on dependencies",
        "cooling down",
        "disk full",
        "blocked DAG",
        "GPU busy",
        "historical error",
        "odd outcome",
    ] {
        assert!(!report.contains(noise), "{noise} leaked into {report}");
    }
}

#[test]
fn newest_known_evidence_first_unknown_last_independent_of_input_order() {
    let rows = vec![
        item(
            SourceKind::Kanban,
            "kanban:b:undated",
            ItemState::NeedsYou,
            0,
            Some("r"),
        ),
        item(
            SourceKind::Kanban,
            "kanban:b:new",
            ItemState::NeedsYou,
            NOW - HOUR,
            Some("r"),
        ),
        item(
            SourceKind::HskTask,
            "runs:/r:task:undated",
            ItemState::NeedsYou,
            0,
            Some("r"),
        ),
        item(
            SourceKind::Kanban,
            "kanban:b:old",
            ItemState::NeedsYou,
            NOW - 5 * HOUR,
            Some("r"),
        ),
        item(
            SourceKind::HskTask,
            "runs:/r:task:old",
            ItemState::NeedsYou,
            NOW - 5 * HOUR,
            Some("r"),
        ),
        item(
            SourceKind::OmhDag,
            "omh_dag:/d:node:x",
            ItemState::NeedsYou,
            NOW - 30 * HOUR,
            Some("r"),
        ),
    ];
    let expected = [
        "kanban:b:new",
        "runs:/r:task:old",
        "kanban:b:old",
        "omh_dag:/d:node:x",
        "runs:/r:task:undated",
        "kanban:b:undated",
    ];
    let forward = NeedsView::from_public_rows(&rows, vec![]);
    let reversed = NeedsView::from_public_rows(rows.iter().rev(), vec![]);
    assert_eq!(keys(&forward), expected);
    assert_eq!(keys(&reversed), expected);
    assert_eq!(forward.needs[4].when_ms, None);
    let report = forward.report(NOW);
    assert!(
        report.contains("- 1d ago  omh dag: title omh_dag:/d:node:x -- r"),
        "{report}"
    );
    assert!(
        report.contains("- unknown  kanban card: title kanban:b:undated -- r"),
        "{report}"
    );
    // A duplicated key is listed once.
    let doubled: Vec<_> = rows.iter().chain(rows.iter()).collect();
    assert_eq!(
        NeedsView::from_public_rows(doubled, vec![]).total(),
        rows.len()
    );
}

#[test]
fn no_attention_is_distinguished_from_unavailable_pending_and_partial_sources() {
    let mut quiet = app(&["runs", "kanban"]);
    feed(&mut quiet, Source::Runs, vec![], 0);
    feed(&mut quiet, Source::Kanban, vec![], 0);
    let view = quiet.needs_view();
    assert!(view.complete());
    assert_eq!(
        view.headline(),
        "Nothing needs you; 2/2 enabled sources observed."
    );
    quiet.screen = Screen::NeedsYou;
    let frame = runtime::text_frame(&quiet, 120, 36).unwrap();
    assert!(frame.contains("Nothing is waiting on you"), "{frame}");
    assert!(
        frame.contains("Sources checked  2/2") && frame.contains("F5 refresh"),
        "{frame}"
    );
    assert!(
        !frame.contains("a ack") && !frame.contains("Enter open"),
        "{frame}"
    );

    let mut pending = app(&["runs", "kanban"]);
    feed(&mut pending, Source::Runs, vec![], 0);
    let view = pending.needs_view();
    assert!(!view.complete());
    assert_eq!(
        view.headline(),
        "No attention found, but coverage is incomplete (1/2 enabled sources observed; kanban not yet observed)."
    );

    let mut down = app(&["runs", "kanban"]);
    feed(&mut down, Source::Runs, vec![], 0);
    fail(&mut down, Source::Kanban, "kanban command timed out");
    let view = down.needs_view();
    assert_eq!(
        view.observations[1],
        (
            Source::Kanban,
            Observation::Unavailable {
                error: "kanban command timed out".into(),
                last_good: None
            }
        )
    );
    assert!(view.headline().contains("kanban unavailable"));
    assert!(!view.headline().starts_with("Nothing"));
    let report = view.report(NOW);
    assert!(
        report.contains("kanban: unavailable (kanban command timed out); never observed"),
        "{report}"
    );
    down.screen = Screen::NeedsYou;
    let frame = runtime::text_frame(&down, 120, 36).unwrap();
    assert!(!frame.contains("Nothing is waiting on you"), "{frame}");
    assert!(
        frame.contains("Incomplete coverage") && frame.contains("s details"),
        "{frame}"
    );
    assert!(frame.contains("Absence of rows is not evidence"), "{frame}");

    let mut partial = app(&["runs"]);
    feed(&mut partial, Source::Runs, vec![], 2);
    let view = partial.needs_view();
    assert!(!view.complete());
    assert!(
        view.headline().contains("runs partial"),
        "{}",
        view.headline()
    );
    assert!(view.report(NOW).contains("2 unreadable records skipped"));

    let none = app(&["routes"]);
    assert_eq!(
        none.needs_view().headline(),
        "No fleet sources are enabled, so attention cannot be observed."
    );
}

#[test]
fn rows_retained_from_a_failed_source_are_marked_stale() {
    let mut a = app(&["kanban"]);
    feed(
        &mut a,
        Source::Kanban,
        vec![item(
            SourceKind::Kanban,
            "kanban:default:r1",
            ItemState::NeedsYou,
            NOW - HOUR,
            None,
        )],
        0,
    );
    assert!(!a.needs_view().needs[0].stale);
    fail(&mut a, Source::Kanban, "kanban command timed out");
    let view = a.needs_view();
    assert_eq!(keys(&view), ["kanban:default:r1"]);
    assert!(view.needs[0].stale);
    assert!(!view.needs[0].explicit_reason);
    assert_eq!(view.needs[0].reason, NO_REASON);
    assert!(
        view.headline()
            .starts_with("1 need you; coverage is incomplete")
    );
    let report = view.report(NOW);
    assert!(report.contains("[stale: source unavailable]"), "{report}");
    assert!(report.contains("rows retained from 0s ago"), "{report}");
}

#[test]
fn untrusted_text_is_sanitized_bounded_and_keys_are_never_printed() {
    let hostile = "\u{1b}[31mred\u{1b}[0m\nnext\u{202E}evil\u{200B}\tend";
    let long = "x".repeat(5 * TEXT_LIMIT);
    let mut rows = vec![
        FleetItem {
            title: long.clone(),
            ..item(
                SourceKind::Kanban,
                "kanban:default:/secret/path",
                ItemState::NeedsYou,
                NOW - HOUR,
                Some(hostile),
            )
        },
        item(
            SourceKind::Kanban,
            "kanban:default:blank",
            ItemState::NeedsYou,
            NOW - HOUR,
            Some("  \n "),
        ),
    ];
    for i in 0..ROW_LIMIT + 1 {
        rows.push(item(
            SourceKind::Kanban,
            &format!("kanban:bulk:{i:04}"),
            ItemState::NeedsYou,
            NOW - 2 * HOUR,
            Some("bulk"),
        ));
    }
    let view = NeedsView::from_public_rows(&rows, vec![]);
    assert_eq!(view.total(), ROW_LIMIT + 3);
    assert_eq!(view.needs.len(), ROW_LIMIT);
    assert_eq!(view.omitted, 3);
    let first = &view.needs[0];
    assert_eq!(first.reason, "[31mred [0m next evil end");
    assert!(first.title.chars().count() <= TEXT_LIMIT);
    assert!(first.title.ends_with("..."));
    assert_eq!(view.needs[1].reason, NO_REASON);
    let report = view.report(NOW);
    assert!(!report.contains(['\u{1b}', '\u{202E}', '\u{200B}', '\t']));
    assert!(!report.contains("/secret/path"));
    assert!(report.contains("... and 3 more"));
    assert_eq!(sanitize("a\u{0}b\u{7f}c", 10), "a b c");
    assert_eq!(sanitize("abcdef", 5), "ab...");
}

#[test]
fn key_5_opens_needs_you_and_enter_selects_the_row_in_fleet() {
    let mut a = app(&ALL_FLEET);
    noisy_fleet(&mut a);
    assert!(a.screen == Screen::Fleet, "default screen must stay Fleet");
    let fleet = runtime::text_frame(&a, 120, 36).unwrap();
    assert!(
        fleet.contains("4 Runs  5 Needs you 4  "),
        "the tab and its count are drawn on Fleet too: {fleet}"
    );
    press(&mut a, KeyCode::Char('5'));
    assert!(a.screen == Screen::NeedsYou);
    let frame = runtime::text_frame(&a, 120, 36).unwrap();
    assert!(frame.contains("5 Needs you"), "{frame}");
    assert!(frame.contains("Needs you / 4, newest first"), "{frame}");
    assert!(frame.contains("review required"), "{frame}");
    assert!(!frame.contains("supervisor died"), "{frame}");
    press(&mut a, KeyCode::Char('/'));
    assert!(
        !a.filtering,
        "filter typing must not leak into the hidden Fleet filter"
    );
    press(&mut a, KeyCode::Down);
    assert_eq!(a.needs_key.as_deref(), Some("kanban:default:b2"));
    press(&mut a, KeyCode::Down);
    press(&mut a, KeyCode::Down);
    assert_eq!(a.needs_key.as_deref(), Some("kanban:default:r1"));
    let effects = press(&mut a, KeyCode::Enter);
    assert!(a.screen == Screen::Fleet);
    assert_eq!(a.filter, "kanban:default:r1");
    assert_eq!(a.visible[a.selected].key, "kanban:default:r1");
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::Details(i) if i.key == "kanban:default:r1"))
    );
    press(&mut a, KeyCode::Char('5'));
    press(&mut a, KeyCode::Up);
    assert_eq!(
        a.needs_key.as_deref(),
        Some("runs:/fixture/run:task:review")
    );
}

#[test]
fn ascii_needs_you_frame_is_ascii() {
    let mut a = App::new(
        Config {
            glyphs: "ascii".into(),
            enabled_sources: vec!["kanban".into()],
            ..Default::default()
        },
        PathBuf::from("/fixture"),
        NOW,
    );
    feed(
        &mut a,
        Source::Kanban,
        vec![item(
            SourceKind::Kanban,
            "kanban:b:1",
            ItemState::NeedsYou,
            NOW - HOUR,
            Some("型 review"),
        )],
        0,
    );
    a.screen = Screen::NeedsYou;
    for help in [false, true] {
        a.help = help;
        let frame = runtime::text_frame(&a, 120, 36).unwrap();
        assert!(frame.is_ascii(), "{frame}");
    }
}

fn ledger_fixture(root: &std::path::Path) -> Config {
    let run = root.join("runs/needs-fixture");
    fs::create_dir_all(run.join("tasks/review-old")).unwrap();
    fs::create_dir_all(run.join("tasks/review-note")).unwrap();
    let ts = |hours: u64| NOW - hours * HOUR;
    let lines = [
        format!(r#"{{"type":"run_started","run_id":"needs-fixture","tasks":8,"concurrency":1,"mode":"inproc","ts":{}}}"#, ts(10)),
        format!(r#"{{"type":"task_finished","task_id":"review-old","attempt":1,"status":"done","accepted":false,"wall_ms":1,"ts":{}}}"#, ts(9)),
        format!(r#"{{"type":"task_finished","task_id":"review-note","attempt":1,"status":"done","accepted":null,"wall_ms":1,"ts":{}}}"#, ts(5)),
        format!(r#"{{"type":"task_finished","task_id":"review-new","attempt":1,"status":"done","accepted":false,"wall_ms":1,"ts":{}}}"#, ts(1)),
        r#"{"type":"task_finished","task_id":"review-undated","attempt":1,"status":"done","accepted":false,"wall_ms":1}"#.to_string(),
        format!(r#"{{"type":"task_finished","task_id":"crashed","attempt":1,"status":"failed","wall_ms":1,"ts":{}}}"#, ts(2)),
        format!(r#"{{"type":"task_blocked","task_id":"deps","ts":{}}}"#, ts(3)),
        format!(r#"{{"type":"task_blocked","task_id":"cooldown","until_ms":{},"ts":{}}}"#, NOW + 30_000, ts(3)),
        format!(r#"{{"type":"task_started","task_id":"busy","attempt":1,"ts":{}}}"#, ts(4)),
    ];
    fs::write(run.join("run.jsonl"), lines.join("\n") + "\n").unwrap();
    fs::write(
        run.join("tasks/review-old/acceptance.json"),
        r#"{"passed":false,"checks":[{"kind":"contains","passed":false,"reasons":["missing citation"]}]}"#,
    )
    .unwrap();
    fs::write(
        run.join("tasks/review-note/result.json"),
        r#"{"acceptance_note":"judge unavailable; decide manually"}"#,
    )
    .unwrap();
    let mut c = Config {
        enabled_sources: vec!["runs".into()],
        once_wait_ms: 10_000,
        ..Default::default()
    };
    c.sources.runs_root = root.join("runs");
    c.env_files.clear();
    c
}

#[tokio::test]
async fn once_needs_you_reads_a_real_runs_ledger_and_orders_the_evidence() {
    let temp = tempfile::tempdir().unwrap();
    let c = ledger_fixture(temp.path());
    let backends = runtime::Backends {
        clock: Arc::new(FixedClock(NOW)),
        ..Default::default()
    };
    let output = runtime::once_screen(
        c.clone(),
        backends.clone(),
        temp.path().into(),
        StartScreen::NeedsYou,
        (120, 36),
    )
    .await
    .unwrap();
    assert!(output.contains("5 Needs you"), "{output}");
    assert!(
        output.contains("Needs you: 4 need you; 1/1 enabled sources observed."),
        "{output}"
    );
    let listed: Vec<&str> = output.lines().filter(|l| l.starts_with("- ")).collect();
    assert_eq!(
        listed,
        [
            "- 1h ago  hsk task: review-new -- not accepted: acceptance check failed",
            "- 5h ago  hsk task: review-note -- judge unavailable; decide manually",
            "- 9h ago  hsk task: review-old -- not accepted: missing citation",
            "- unknown  hsk task: review-undated -- not accepted: acceptance check failed",
        ],
        "{output}"
    );
    assert!(output.contains("runs: observed 0s ago"), "{output}");
    for noise in [
        "crashed",
        "deps",
        "cooldown",
        "busy",
        "supervisor died",
        "rate limited",
    ] {
        assert!(!output.contains(noise), "{noise} leaked: {output}");
    }
    assert!(
        !output.contains(&temp.path().display().to_string()),
        "paths leaked: {output}"
    );
    // The default one-shot output is the unchanged Fleet frame.
    let fleet = runtime::once(c, backends, temp.path().into())
        .await
        .unwrap();
    assert!(fleet.contains("Sources (count; Unknown):"));
    assert!(!fleet.contains("Needs you:"));
    assert!(fleet.contains("5 Needs you 4"), "{fleet}");
}

#[test]
fn unresolved_public_review_survives_finished_parent_age_and_private_sibling() {
    let mut app = app(&["runs"]);
    app.config.sources.private_prefixes = vec!["restricted".into()];
    app.config.sources.private_prefixes_replace_defaults = true;
    let at = NOW - 120 * HOUR;
    let parent = "runs:/fixture/mixed";
    let public = task(
        "runs:/fixture/mixed:task:legal-notice",
        parent,
        ItemState::NeedsYou,
        at,
        Some("approval pending"),
    );
    let mut protected = task(
        "runs:/fixture/mixed:task:hidden-sibling",
        parent,
        ItemState::NeedsYou,
        at - 1,
        Some("sensitive reason"),
    );
    protected.origin.board = Some("restricted-board".into());
    feed(
        &mut app,
        Source::Runs,
        vec![
            item(SourceKind::HskRun, parent, ItemState::Done, at, None),
            public.clone(),
            protected,
        ],
        0,
    );
    assert!(
        !app.fleet_age_visible(&public),
        "fixture must be older than the Fleet view window"
    );
    let view = app.needs_view();
    assert_eq!(keys(&view), [public.key.as_str()]);
    assert!(view.complete());
    let body = view.report(NOW);
    assert!(body.contains("approval pending"));
    assert!(body.contains(&format!(
        "inactive ledger horizon {}d",
        app.config.sources.max_age_days
    )));
    assert!(!body.contains("hidden-sibling"));
    assert!(!body.contains("sensitive reason"));
}
