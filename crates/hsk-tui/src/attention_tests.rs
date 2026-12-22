//! Acknowledge, snooze and age buckets on Needs you; the single needs-you rule; jump to tmux.
use crate::{
    Config,
    app::*,
    attention::{Attention, DAY_MS, Hidden, WEEK_MS, write_atomic},
    jump::{self, Jump},
    needs::{Bucket, OLDER_ROW, Row},
    runtime, snapshot,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hsk_sources::{
    CommandOutput, FakeCommandRunner, FleetItem, ItemState, Origin, SourceError, SourceKind,
    SourceSnapshot,
};
use ratatui::style::Modifier;
use std::{fs, path::PathBuf};

const NOW: u64 = 1_700_000_000_000;
const HOUR: u64 = 3_600_000;

fn item(source: SourceKind, key: &str, state: ItemState, updated_ms: u64) -> FleetItem {
    FleetItem {
        model_evidence: None,
        origin: Default::default(),
        key: key.into(),
        source,
        title: format!("title {key}"),
        state,
        detail: String::new(),
        updated_ms,
        attention: None,
        open_hint: None,
        parent: None,
    }
}
fn card(id: &str, updated_ms: u64) -> FleetItem {
    FleetItem {
        attention: Some(format!("blocked on {id}")),
        ..item(
            SourceKind::Kanban,
            &format!("kanban:ops:{id}"),
            ItemState::Blocked,
            updated_ms,
        )
    }
}
fn app() -> App {
    let config = Config {
        enabled_sources: ["runs", "tmux", "kanban", "codex", "dags"]
            .map(str::to_owned)
            .to_vec(),
        ..Default::default()
    };
    App::new(config, PathBuf::from("/fixture"), NOW)
}
fn feed(app: &mut App, source: Source, items: Vec<FleetItem>) {
    app.update(Msg::Snapshot(
        source,
        Snapshot::Fleet(SourceSnapshot {
            items,
            skipped: 0,
            error: None,
            fetched_ms: NOW,
        }),
    ));
}
/// Send a key and perform any attention save it asks for, as the runtime would.
fn press(app: &mut App, code: KeyCode) -> Vec<Effect> {
    let mut rest = vec![];
    for effect in app.update(Msg::Key(KeyEvent::new(code, KeyModifiers::NONE))) {
        match effect {
            Effect::SaveAttention(save) => save.run().unwrap(),
            other => rest.push(other),
        }
    }
    rest
}
fn chars(app: &mut App, keys: &str) {
    for c in keys.chars() {
        press(app, KeyCode::Char(c));
    }
}
fn needs_keys(app: &App) -> Vec<String> {
    app.needs_view()
        .needs
        .iter()
        .map(|n| n.key.clone())
        .collect()
}
fn frame(app: &App) -> String {
    runtime::text_frame(app, 120, 36).unwrap()
}
fn select(app: &mut App, key: &str) {
    app.selected = app.visible.iter().position(|i| i.key == key).unwrap();
}
fn two_cards(app: &mut App) {
    feed(
        app,
        Source::Kanban,
        vec![card("a", NOW - HOUR), card("b", NOW - 2 * HOUR)],
    );
}

#[test]
fn ack_hides_until_updated_ms_changes() {
    let mut a = app();
    two_cards(&mut a);
    chars(&mut a, "5");
    assert_eq!(needs_keys(&a), ["kanban:ops:a", "kanban:ops:b"]);
    chars(&mut a, "a");
    assert!(
        a.notice.starts_with("Acknowledged: title kanban:ops:a"),
        "{}",
        a.notice
    );
    assert_eq!(needs_keys(&a), ["kanban:ops:b"]);
    assert_eq!(a.needs_count(), 1);
    assert_eq!(
        a.needs_key.as_deref(),
        Some("kanban:ops:b"),
        "the cursor moves to the row that took the acknowledged row's place"
    );
    // The same snapshot again, and the passing of time, change nothing.
    two_cards(&mut a);
    a.update(Msg::Tick(NOW + 40 * DAY_MS));
    assert_eq!(needs_keys(&a), ["kanban:ops:b"]);
    // New activity on the card brings it back.
    feed(
        &mut a,
        Source::Kanban,
        vec![card("a", NOW + 40 * DAY_MS), card("b", NOW - 2 * HOUR)],
    );
    assert_eq!(needs_keys(&a), ["kanban:ops:a", "kanban:ops:b"]);
    assert_eq!(a.needs_count(), 2);
}

#[test]
fn snooze_expires_with_the_injected_clock() {
    for (key, length) in [('z', DAY_MS), ('Z', WEEK_MS)] {
        let mut a = app();
        two_cards(&mut a);
        chars(&mut a, "5");
        press(&mut a, KeyCode::Char(key));
        assert!(a.notice.starts_with("Snoozed"), "{}", a.notice);
        assert_eq!(needs_keys(&a), ["kanban:ops:b"]);
        // Activity does not end a snooze; only the deadline does.
        feed(
            &mut a,
            Source::Kanban,
            vec![card("a", NOW - 1), card("b", NOW - 2 * HOUR)],
        );
        a.update(Msg::Tick(NOW + length - 1));
        assert_eq!(needs_keys(&a), ["kanban:ops:b"]);
        assert_eq!(a.group_name(&card("a", NOW - 1)), "quiet");
        a.update(Msg::Tick(NOW + length));
        assert_eq!(needs_keys(&a), ["kanban:ops:a", "kanban:ops:b"]);
        assert_eq!(a.group_name(&card("a", NOW - 1)), "needs you");
    }
}

#[test]
fn undo_reverts_the_last_ack_or_snooze() {
    let mut a = app();
    two_cards(&mut a);
    chars(&mut a, "5u");
    assert_eq!(a.notice, "Nothing to undo");
    chars(&mut a, "az");
    assert!(needs_keys(&a).is_empty());
    chars(&mut a, "u");
    assert!(
        a.notice.starts_with("Undid the last ack or snooze"),
        "{}",
        a.notice
    );
    assert_eq!(needs_keys(&a), ["kanban:ops:b"]);
    assert_eq!(a.needs_key.as_deref(), Some("kanban:ops:b"));
    chars(&mut a, "u");
    assert_eq!(needs_keys(&a), ["kanban:ops:a", "kanban:ops:b"]);
    // An ack over a snooze undoes back to the snooze, not to nothing.
    a.needs_key = Some("kanban:ops:a".into());
    chars(&mut a, "zA");
    a.needs_key = Some("kanban:ops:a".into());
    chars(&mut a, "a");
    assert_eq!(
        a.attention.hidden("kanban:ops:a", NOW - HOUR, NOW),
        Some(Hidden::Acked)
    );
    assert_eq!(
        a.needs_key.as_deref(),
        Some("kanban:ops:b"),
        "with hidden rows listed, the cursor steps past the row that stays"
    );
    chars(&mut a, "u");
    assert_eq!(
        a.attention.hidden("kanban:ops:a", NOW - HOUR, NOW),
        Some(Hidden::Snoozed(DAY_MS))
    );
}

#[test]
fn missing_or_corrupt_state_file_starts_empty_and_is_replaced_on_save() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state/hsk/attention.json");
    assert!(Attention::load(&path).hidden("k", 1, NOW).is_none());
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    for corrupt in [
        &b"{\"version\":1,\"items\":{\"k\":{\"acked_at\":"[..],
        b"\xff\xfe not json",
        b"[1,2,3]",
        b"{\"items\":{\"k\":\"wrong shape\"}}",
        b"",
    ] {
        fs::write(&path, corrupt).unwrap();
        let mut a = app();
        a.attention = Attention::load(&path);
        two_cards(&mut a);
        assert_eq!(a.needs_count(), 2);
        chars(&mut a, "5a");
        let reloaded = Attention::load(&path);
        assert_eq!(
            reloaded.hidden("kanban:ops:a", NOW - HOUR, NOW),
            Some(Hidden::Acked)
        );
    }
    // An empty path (the in-memory default) reads and writes nothing.
    let mut a = app();
    a.attention = Attention::load(std::path::Path::new(""));
    two_cards(&mut a);
    let effects = a.update(Msg::Key(KeyEvent::new(
        KeyCode::Char('5'),
        KeyModifiers::NONE,
    )));
    assert!(effects.is_empty());
    let effects = a.update(Msg::Key(KeyEvent::new(
        KeyCode::Char('a'),
        KeyModifiers::NONE,
    )));
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::SaveAttention(_)))
    );
    assert_eq!(a.needs_count(), 1);
}

#[test]
fn state_is_written_atomically_and_round_trips() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("deep/er/attention.json");
    let mut a = app();
    a.attention = Attention::load(&path);
    two_cards(&mut a);
    chars(&mut a, "5");
    // Hold the first save back, as a slow disk would, and let the second one land first.
    let mut first = a.update(Msg::Key(KeyEvent::new(
        KeyCode::Char('a'),
        KeyModifiers::NONE,
    )));
    let Some(Effect::SaveAttention(first)) = first.pop() else {
        panic!("ack must ask for a save");
    };
    assert!(!path.exists(), "update itself performs no I/O");
    chars(&mut a, "Z");
    let newest = fs::read_to_string(&path).unwrap();
    first.run().unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        newest,
        "a late older snapshot must not replace a newer one"
    );
    // The file holds, per key, acked_at, snoozed_until and the item's updated_ms.
    let json: serde_json::Value = serde_json::from_str(&newest).unwrap();
    assert_eq!(json["items"]["kanban:ops:a"]["acked_at"], NOW);
    assert_eq!(json["items"]["kanban:ops:a"]["updated_ms"], NOW - HOUR);
    assert!(json["items"]["kanban:ops:a"]["snoozed_until"].is_null());
    assert_eq!(
        json["items"]["kanban:ops:b"]["snoozed_until"],
        NOW + WEEK_MS
    );
    assert_eq!(json["items"]["kanban:ops:b"]["updated_ms"], NOW - 2 * HOUR);
    // Only the finished file remains: the temporary file was renamed over it.
    let names: Vec<_> = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["attention.json"]);
    let reloaded = Attention::load(&path);
    assert_eq!(
        reloaded.hidden("kanban:ops:a", NOW - HOUR, NOW),
        Some(Hidden::Acked)
    );
    assert_eq!(
        reloaded.hidden("kanban:ops:b", 0, NOW + 1),
        Some(Hidden::Snoozed(WEEK_MS - 1))
    );
    // A failed write reports an error and leaves the previous file whole.
    let blocked = temp.path().join("deep/er/attention.json/child.json");
    assert!(write_atomic(&blocked, b"{}").is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), newest);
}

/// A fleet where the old wide rule and the attention rule disagree.
fn mixed_fleet(a: &mut App) {
    two_cards(a);
    feed(
        a,
        Source::Runs,
        vec![
            FleetItem {
                attention: Some("supervisor died".into()),
                ..item(
                    SourceKind::HskRun,
                    "runs:/fixture/dead",
                    ItemState::Failed,
                    NOW - HOUR,
                )
            },
            FleetItem {
                attention: Some("not accepted".into()),
                ..item(
                    SourceKind::HskRun,
                    "runs:/fixture/review",
                    ItemState::NeedsYou,
                    NOW - HOUR,
                )
            },
        ],
    );
    feed(
        a,
        Source::Dags,
        vec![item(
            SourceKind::OmhDag,
            "dags:blocked",
            ItemState::Blocked,
            NOW - HOUR,
        )],
    );
    feed(
        a,
        Source::Tmux,
        vec![item(
            SourceKind::Tmux,
            "tmux:dev:0.1",
            ItemState::Running,
            NOW,
        )],
    );
    feed(a, Source::Codex, vec![]);
}
fn assert_counts(a: &mut App, n: usize) {
    a.screen = Screen::Fleet;
    let fleet = frame(a);
    assert!(fleet.contains(&format!("NEEDS YOU  {n} ")), "{fleet}");
    assert!(fleet.contains(&format!("needs you {n}  ")), "{fleet}");
    assert!(fleet.contains(&format!("5 Needs you {n}  ")), "{fleet}");
    assert_eq!(
        a.visible
            .iter()
            .filter(|i| a.group_name(i) == "needs you")
            .count(),
        n
    );
    a.screen = Screen::NeedsYou;
    let needs = frame(a);
    assert!(
        needs.contains(&format!("Needs you / {n}, newest first")),
        "{needs}"
    );
    assert!(needs.contains(&format!("5 Needs you {n}  ")), "{needs}");
    assert_eq!(a.needs_view().total(), n);
    assert_eq!(a.needs_count(), n);
}

#[test]
fn fleet_heading_pulse_bar_tab_and_screen_agree_before_and_after_ack() {
    let mut a = app();
    mixed_fleet(&mut a);
    assert_counts(&mut a, 3);
    // Failures and blocks without owner-attention evidence are listed, but not as needs you.
    a.screen = Screen::Fleet;
    let fleet = frame(&a);
    assert!(fleet.contains("FAILED / BLOCKED  2 "), "{fleet}");
    assert!(fleet.contains("failed 1  "), "{fleet}");
    assert!(fleet.contains("blocked 1  "), "{fleet}");
    // Acknowledge on the Needs you screen, snooze on a Fleet row.
    a.screen = Screen::NeedsYou;
    a.needs_key = Some("kanban:ops:a".into());
    chars(&mut a, "a");
    assert_counts(&mut a, 2);
    a.screen = Screen::Fleet;
    select(&mut a, "kanban:ops:b");
    let index = a.selected;
    chars(&mut a, "z");
    assert!(
        a.notice.starts_with("Snoozed 24 hours: title kanban:ops:b"),
        "{}",
        a.notice
    );
    assert_eq!(a.selected, index, "the cursor stays where the row was");
    assert_counts(&mut a, 1);
    // Both remain on Fleet, in the quiet group, saying why, and dimmed.
    a.screen = Screen::Fleet;
    let fleet = frame(&a);
    assert!(fleet.contains("  set aside 2"), "{fleet}");
    for key in ["kanban:ops:a", "kanban:ops:b"] {
        let row = a.visible.iter().find(|i| i.key == key).unwrap();
        assert_eq!(a.group_name(row), "quiet");
    }
    let quiet = fleet.find("QUIET  2 ").unwrap();
    assert!(fleet.find("acked").unwrap() > quiet, "{fleet}");
    assert!(fleet.find("snoozed 1d").unwrap() > quiet, "{fleet}");
    let buffer = snapshot::buffer(&a, 120, 36).unwrap();
    let y = (0..36)
        .find(|y| {
            (0..60)
                .map(|x| buffer[(x, *y)].symbol())
                .collect::<String>()
                .contains("title kanban:ops:a")
        })
        .unwrap();
    assert!(buffer[(12, y)].modifier.contains(Modifier::DIM));
    // Rows outside the group cannot be acknowledged; undo brings the last one back.
    select(&mut a, "tmux:dev:0.1");
    chars(&mut a, "a");
    assert_eq!(
        a.notice,
        "Only NEEDS YOU rows can be acknowledged or snoozed"
    );
    select(&mut a, "kanban:ops:a");
    chars(&mut a, "Z");
    assert!(
        a.notice.starts_with("Already acknowledged or snoozed"),
        "{}",
        a.notice
    );
    chars(&mut a, "u");
    assert_counts(&mut a, 2);
}

#[test]
fn needs_you_tab_and_count_are_drawn_on_every_screen() {
    let mut a = app();
    mixed_fleet(&mut a);
    for (screen, active) in [
        (Screen::Fleet, "1 Fleet"),
        (Screen::Compose, "2 Compose"),
        (Screen::Catalogs, "3 Catalogs"),
        (Screen::Runs, "4 Runs"),
        (Screen::NeedsYou, "5 Needs you 3"),
    ] {
        a.screen = screen;
        let header = frame(&a).lines().next().unwrap().to_owned();
        assert!(
            header.contains("1 Fleet  2 Compose  3 Catalogs  4 Runs  5 Needs you 3  "),
            "{header}"
        );
        // The active tab alone is underlined.
        let buffer = snapshot::buffer(&a, 120, 36).unwrap();
        let x = header.find(active).unwrap();
        let chars_before = header[..x].chars().count() as u16;
        let rule: String = (chars_before..chars_before + active.len() as u16)
            .map(|x| buffer[(x, 1)].symbol())
            .collect();
        assert_eq!(rule, "─".repeat(active.len()), "{active}");
    }
    // A narrow terminal keeps the tab and its count, shortened.
    a.screen = Screen::Fleet;
    let narrow = runtime::text_frame(&a, 80, 24).unwrap();
    let header = narrow.lines().next().unwrap();
    assert!(
        header.contains("5 Needs you 3") || header.contains("5 Needs 3"),
        "{header}"
    );
}

fn aged_fleet(a: &mut App) {
    let mut cards = vec![
        card("fresh-old", NOW - 20 * HOUR),
        card("fresh-new", NOW - HOUR),
        card("week-old", NOW - 6 * DAY_MS),
        card("week-new", NOW - 2 * DAY_MS),
        card("undated", 0),
    ];
    cards.extend((0..25).map(|i| card(&format!("stale-{i:02}"), NOW - (30 + i) * DAY_MS)));
    feed(a, Source::Kanban, cards);
}

#[test]
fn age_buckets_newest_first_with_older_collapsed_to_one_line() {
    assert_eq!(Bucket::of(Some(NOW - DAY_MS), NOW), Bucket::Day);
    assert_eq!(Bucket::of(Some(NOW - DAY_MS - 1), NOW), Bucket::Week);
    assert_eq!(Bucket::of(Some(NOW - WEEK_MS), NOW), Bucket::Week);
    assert_eq!(Bucket::of(Some(NOW - WEEK_MS - 1), NOW), Bucket::Older);
    assert_eq!(Bucket::of(None, NOW), Bucket::Older);
    let mut a = app();
    aged_fleet(&mut a);
    chars(&mut a, "5");
    let view = a.needs_view();
    assert_eq!(
        view.rows(NOW, false),
        [
            Row::Heading(Bucket::Day, 2),
            Row::Need(0),
            Row::Need(1),
            Row::Heading(Bucket::Week, 2),
            Row::Need(2),
            Row::Need(3),
            Row::Older {
                count: 26,
                open: false
            },
        ]
    );
    assert_eq!(
        view.needs[..5]
            .iter()
            .map(|n| n.key.as_str())
            .collect::<Vec<_>>(),
        [
            "kanban:ops:fresh-new",
            "kanban:ops:fresh-old",
            "kanban:ops:week-new",
            "kanban:ops:week-old",
            "kanban:ops:stale-00",
        ]
    );
    assert_eq!(
        view.needs[29].key, "kanban:ops:undated",
        "unknown age is last"
    );
    let collapsed = frame(&a);
    for text in [
        "Needs you / 30, newest first",
        "LAST 24 HOURS  2 ",
        "THIS WEEK  2 ",
        "OLDER  26  (enter to expand)",
    ] {
        assert_eq!(collapsed.matches(text).count(), 1, "{text}: {collapsed}");
    }
    assert!(!collapsed.contains("stale-"), "{collapsed}");
    let order: Vec<_> = [
        "LAST 24 HOURS",
        "fresh-new",
        "fresh-old",
        "THIS WEEK",
        "week-new",
        "week-old",
        "OLDER",
    ]
    .iter()
    .map(|s| collapsed.find(s).unwrap())
    .collect();
    assert!(order.windows(2).all(|p| p[0] < p[1]), "{collapsed}");
    // Headings are skipped by the cursor; the OLDER line is a row, and Enter toggles it.
    for expected in [
        "kanban:ops:fresh-old",
        "kanban:ops:week-new",
        "kanban:ops:week-old",
        OLDER_ROW,
        OLDER_ROW,
    ] {
        press(&mut a, KeyCode::Down);
        assert_eq!(a.needs_key.as_deref(), Some(expected));
    }
    assert!(press(&mut a, KeyCode::Enter).is_empty());
    assert!(a.screen == Screen::NeedsYou);
    let open = frame(&a);
    assert!(open.contains("OLDER  26  (enter to collapse)"), "{open}");
    assert!(open.contains("stale-00"), "{open}");
    assert!(open.find("stale-00").unwrap() < open.find("stale-01").unwrap());
    press(&mut a, KeyCode::Down);
    assert_eq!(a.needs_key.as_deref(), Some("kanban:ops:stale-00"));
    // Acknowledging inside OLDER updates its count; collapsing hides the rows again.
    chars(&mut a, "a");
    assert_eq!(a.needs_key.as_deref(), Some("kanban:ops:stale-01"));
    a.update(Msg::Tick(NOW + 3000));
    assert!(a.notice.is_empty(), "a toast lasts two seconds");
    press(&mut a, KeyCode::Up);
    press(&mut a, KeyCode::Enter);
    let collapsed = frame(&a);
    assert!(
        collapsed.contains("OLDER  25  (enter to expand)"),
        "{collapsed}"
    );
    assert!(!collapsed.contains("stale-"), "{collapsed}");
    // Enter on an item still opens it in Fleet.
    press(&mut a, KeyCode::Up);
    let effects = press(&mut a, KeyCode::Enter);
    assert!(a.screen == Screen::Fleet);
    assert_eq!(a.visible[a.selected].key, "kanban:ops:week-old");
    assert!(effects.iter().any(|e| matches!(e, Effect::Details(_))));
}

#[test]
fn capital_a_lists_acknowledged_and_snoozed_rows_dimmed_with_their_reason() {
    let mut a = app();
    two_cards(&mut a);
    for source in [Source::Runs, Source::Tmux, Source::Codex, Source::Dags] {
        feed(&mut a, source, vec![]);
    }
    chars(&mut a, "5aZ");
    let hidden = frame(&a);
    assert!(
        hidden.contains("Needs you  (2 acked or snoozed, A shows)"),
        "{hidden}"
    );
    assert!(hidden.contains("Nothing is waiting on you; the rest is acknowledged or snoozed"));
    assert!(!hidden.contains("title kanban:ops:a"), "{hidden}");
    a.update(Msg::Tick(NOW + HOUR));
    chars(&mut a, "A");
    assert_eq!(a.notice, "Showing 2 acknowledged or snoozed");
    let shown = frame(&a);
    assert!(shown.contains("(2 acked or snoozed, shown)"), "{shown}");
    let buffer = snapshot::buffer(&a, 120, 36).unwrap();
    for (title, reason) in [
        ("title kanban:ops:a", "acked"),
        ("title kanban:ops:b", "snoozed 6d"),
    ] {
        let line = shown.lines().position(|l| l.contains(title)).unwrap();
        let text = shown.lines().nth(line).unwrap();
        assert!(text.contains(reason), "{text}");
        assert!(!text.contains("blocked on"), "{text}");
        let x = text[..text.find(title).unwrap()].chars().count() as u16;
        assert!(buffer[(x, line as u16)].modifier.contains(Modifier::DIM));
    }
    assert_eq!(a.needs_view().total(), 0, "listed, but still not counted");
    assert_eq!(a.needs_count(), 0);
    assert!(shown.contains("5 Needs you 0  "), "{shown}");
    chars(&mut a, "A");
    assert!(!frame(&a).contains("title kanban:ops:a"));
}

fn pane(target: &str, cwd: Option<&str>) -> FleetItem {
    FleetItem {
        open_hint: Some(format!("tmux switch-client -t '{target}'")),
        origin: Origin {
            project: cwd.map(str::to_owned),
            ..Default::default()
        },
        ..item(
            SourceKind::Tmux,
            &format!("tmux:{target}"),
            ItemState::Idle,
            NOW,
        )
    }
}
fn session(source: SourceKind, key: &str, cwd: &str) -> FleetItem {
    FleetItem {
        origin: Origin {
            project: Some(cwd.into()),
            ..Default::default()
        },
        ..item(source, key, ItemState::Running, NOW)
    }
}
fn ok() -> Result<CommandOutput, SourceError> {
    Ok(CommandOutput {
        status: 0,
        stdout: vec![],
        stderr: vec![],
    })
}
/// Apply `OpenTmux` effects the way the runtime does, through the given runner.
fn run_jumps(a: &App, effects: Vec<Effect>, runner: &FakeCommandRunner) -> Vec<Result<(), String>> {
    effects
        .into_iter()
        .filter_map(|e| match e {
            Effect::OpenTmux(target) => Some(jump::switch(runner, &a.config, &target)),
            _ => None,
        })
        .collect()
}
fn calls(runner: &FakeCommandRunner) -> Vec<(String, Vec<String>)> {
    runner
        .calls()
        .into_iter()
        .map(|c| (c.program, c.args))
        .collect()
}

#[test]
fn enter_on_a_tmux_row_switches_the_client_only_inside_tmux() {
    let runner = FakeCommandRunner::new([ok()]);
    let mut a = app();
    a.config.runtime.in_tmux = true;
    feed(&mut a, Source::Tmux, vec![pane("dev:0.1", None)]);
    select(&mut a, "tmux:dev:0.1");
    let effects = press(&mut a, KeyCode::Enter);
    assert!(matches!(&effects[..], [Effect::OpenTmux(t)] if t == "dev:0.1"));
    assert_eq!(a.notice, "Switching to tmux pane dev:0.1");
    assert_eq!(run_jumps(&a, effects, &runner), [Ok(())]);
    assert_eq!(
        calls(&runner),
        [(
            "tmux".to_owned(),
            vec![
                "switch-client".to_owned(),
                "-t".to_owned(),
                "dev:0.1".to_owned()
            ]
        )]
    );
    // Outside tmux: the exact command in a toast, and nothing is run.
    let runner = FakeCommandRunner::new([ok()]);
    a.config.runtime.in_tmux = false;
    let effects = press(&mut a, KeyCode::Enter);
    assert!(effects.is_empty());
    assert_eq!(
        a.notice,
        "Not inside tmux; run: tmux switch-client -t dev:0.1"
    );
    assert_eq!(
        jump::switch(&runner, &a.config, "dev:0.1"),
        Err("Not inside tmux; run: tmux switch-client -t dev:0.1".into())
    );
    assert!(runner.calls().is_empty());
}

#[test]
fn a_failed_switch_reports_the_error_text() {
    let mut config = Config::default();
    config.runtime.in_tmux = true;
    let runner = FakeCommandRunner::new([
        Ok(CommandOutput {
            status: 1,
            stdout: vec![],
            stderr: b"can't find pane: dev:9.9\n".to_vec(),
        }),
        Ok(CommandOutput {
            status: 2,
            stdout: vec![],
            stderr: vec![],
        }),
        Err(SourceError::Timeout),
    ]);
    assert_eq!(
        jump::switch(&runner, &config, "dev:9.9"),
        Err("tmux switch-client failed: can't find pane: dev:9.9".into())
    );
    assert_eq!(
        jump::switch(&runner, &config, "dev:9.9"),
        Err("tmux switch-client failed: exit status 2".into())
    );
    assert_eq!(
        jump::switch(&runner, &config, "dev:9.9"),
        Err("tmux switch-client failed: source timed out".into())
    );
    // The runtime turns that text into an error toast, which stays until dismissed.
    let mut a = app();
    a.update(Msg::ErrorNotice(
        "tmux switch-client failed: exit status 2".into(),
    ));
    a.update(Msg::Tick(NOW + 60_000));
    assert!(frame(&a).contains("tmux switch-client failed: exit status 2"));
}

#[test]
fn an_invalid_target_is_refused_before_anything_runs() {
    for good in ["dev:0.1", "a_b-c.d:1.2", "@3", "%12", "x"] {
        assert!(jump::valid_target(good), "{good}");
    }
    for bad in [
        "",
        "dev 0",
        "dev;reboot",
        "$(id)",
        "a'b",
        "a\"b",
        "é",
        "a/b",
        "a\nb",
        "-t x",
        "a=b",
    ] {
        assert!(!jump::valid_target(bad), "{bad:?}");
    }
    assert!(!jump::valid_target(&"a".repeat(300)));
    let runner = FakeCommandRunner::new([ok(), ok()]);
    let mut a = app();
    a.config.runtime.in_tmux = true;
    feed(
        &mut a,
        Source::Tmux,
        vec![pane("dev;reboot:0.0", None), pane("it's:0.0", None)],
    );
    for key in ["tmux:dev;reboot:0.0", "tmux:it's:0.0"] {
        select(&mut a, key);
        assert!(matches!(a.jump(&a.visible[a.selected]), Jump::Invalid(_)));
        let effects = press(&mut a, KeyCode::Enter);
        assert!(effects.is_empty(), "{key}");
        assert!(a.notice.starts_with("Refused tmux target"), "{}", a.notice);
    }
    assert!(jump::switch(&runner, &a.config, "dev;reboot:0.0").is_err());
    assert!(jump::switch(&runner, &a.config, "").is_err());
    assert!(runner.calls().is_empty());
    // A non-tmux row may carry a tmux hint; it is parsed and held to the same rule.
    let mut hinted = item(SourceKind::Codex, "codex:hinted", ItemState::Running, NOW);
    hinted.open_hint = Some("tmux switch-client -t 'work:2.0'".into());
    assert_eq!(
        a.jump(&hinted),
        Jump::Target {
            target: "work:2.0".into(),
            matched: false
        }
    );
    hinted.open_hint = Some("tmux switch-client -t 'work:2.0'; reboot".into());
    assert!(matches!(a.jump(&hinted), Jump::Invalid(_)));
    hinted.open_hint = Some("cd '/work' && claude --resume 'x'".into());
    assert_eq!(a.jump(&hinted), Jump::NotApplicable);
}

#[test]
fn a_session_row_jumps_only_to_a_single_pane_in_its_directory() {
    let runner = FakeCommandRunner::new([ok(), ok(), ok()]);
    let mut a = app();
    a.config.runtime.in_tmux = true;
    feed(
        &mut a,
        Source::Tmux,
        vec![
            pane("one:0.0", Some("/work/one/")),
            pane("two:0.0", Some("/work/two")),
            pane("two:0.1", Some("/work/two")),
            pane("bare:0.0", None),
        ],
    );
    feed(
        &mut a,
        Source::Codex,
        vec![
            session(SourceKind::Codex, "codex:one", "/work/one"),
            session(SourceKind::Codex, "codex:two", "/work/two"),
            session(SourceKind::Codex, "codex:none", "/work/elsewhere"),
            session(SourceKind::Codex, "codex:relative", "work/one"),
        ],
    );
    // Exactly one pane: offered in the detail pane, and Enter switches to it.
    select(&mut a, "codex:one");
    assert!(frame(&a).contains("enter tmux switch-client -t one:0.0"));
    let effects = press(&mut a, KeyCode::Enter);
    assert!(matches!(&effects[..], [Effect::OpenTmux(t)] if t == "one:0.0"));
    assert_eq!(run_jumps(&a, effects, &runner), [Ok(())]);
    assert_eq!(calls(&runner).len(), 1);
    assert_eq!(calls(&runner)[0].1, ["switch-client", "-t", "one:0.0"]);
    // Several panes: said in the detail pane; Enter does not switch.
    select(&mut a, "codex:two");
    assert_eq!(a.jump(&a.visible[a.selected]), Jump::Ambiguous(2));
    assert!(frame(&a).contains("2 panes share this directory; enter does nothing"));
    let effects = press(&mut a, KeyCode::Enter);
    assert!(effects.is_empty());
    assert!(a.notice.starts_with("2 tmux panes share"), "{}", a.notice);
    // No pane: the same.
    select(&mut a, "codex:none");
    assert_eq!(a.jump(&a.visible[a.selected]), Jump::NoMatch);
    assert!(frame(&a).contains("no pane is in this session's directory"));
    assert!(press(&mut a, KeyCode::Enter).is_empty());
    // A session without an absolute directory, and rows of other kinds, have no tmux line.
    select(&mut a, "codex:relative");
    assert_eq!(a.jump(&a.visible[a.selected]), Jump::NotApplicable);
    assert!(press(&mut a, KeyCode::Enter).is_empty());
    assert_eq!(a.jump(&card("x", NOW)), Jump::NotApplicable);
    assert_eq!(
        calls(&runner).len(),
        1,
        "nothing ran for the unmatched rows"
    );
    // Claude, Hermes and OMP sessions match the same way.
    for source in [SourceKind::Claude, SourceKind::Hermes, SourceKind::Omp] {
        assert_eq!(
            a.jump(&session(source, "s:1", "/work/one")),
            Jump::Target {
                target: "one:0.0".into(),
                matched: true
            }
        );
    }
}

#[test]
fn tmux_reader_records_the_pane_directory_without_reading_pane_contents() {
    let runner = FakeCommandRunner::new([Ok(CommandOutput {
        status: 0,
        stdout: b"dev:0.1|edit|vim|4242|1700000000|/work/one\nold:0.0|logs|tail|7|1700000000\n"
            .to_vec(),
        stderr: vec![],
    })]);
    let mut reader = hsk_sources::tmux::TmuxReader::default();
    let snapshot = reader.refresh(&runner, &Default::default(), NOW);
    assert_eq!(snapshot.error, None);
    assert_eq!(snapshot.items.len(), 2);
    assert_eq!(
        snapshot.items[0].origin.project.as_deref(),
        Some("/work/one")
    );
    assert_eq!(snapshot.items[1].origin.project, None);
    let call = &runner.calls()[0];
    assert_eq!(call.args[..3], ["list-panes", "-a", "-F"]);
    assert!(call.args[3].ends_with("|#{pane_current_path}"));
    assert!(!call.args.iter().any(|a| a.contains("capture")));
}
