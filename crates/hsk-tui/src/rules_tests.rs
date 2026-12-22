//! Route-rule and privacy-warning behaviour of the cockpit: fallback chains obey the catalog
//! and the cost gate, a serving fallback is visible, and missing owner prefixes are reported.
use crate::{Config, app::*, runtime};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hsk_sources::{
    ItemState, SourceSnapshot,
    routes::{Cost, Route},
};

const URL: &str = "http://127.0.0.1:9/v1";

fn route(id: &str, cost: Cost) -> Route {
    Route {
        output_modalities: None,
        id: id.into(),
        group: "lab".into(),
        context_length: None,
        base_url: URL.into(),
        api_key_env: None,
        cost,
    }
}
fn app(fallbacks: &[&str], catalog: &[(&str, Cost)]) -> App {
    let mut config = Config {
        prompt_route: "lab/primary".into(),
        plan_route: "lab/primary".into(),
        plan_fallback_routes: fallbacks.iter().map(|id| (*id).to_owned()).collect(),
        enabled_sources: vec!["routes".into()],
        ..Config::default()
    };
    config.runtime.colorterm = "truecolor".into();
    config.runtime.term = "xterm-256color".into();
    let mut app = App::new(config, ".".into(), 1_000);
    catalog_arrives(&mut app, catalog);
    app.compose.intent = "test".into();
    app.screen = Screen::Compose;
    app
}
fn catalog_arrives(app: &mut App, catalog: &[(&str, Cost)]) {
    app.update(Msg::Snapshot(
        Source::Routes,
        Snapshot::Routes(SourceSnapshot {
            items: catalog.iter().map(|(id, cost)| route(id, *cost)).collect(),
            skipped: 0,
            error: None,
            fetched_ms: 1_000,
        }),
    ));
}
fn key(app: &mut App, code: KeyCode) -> Vec<Effect> {
    app.update(Msg::Key(KeyEvent::new(code, KeyModifiers::NONE)))
}
fn ctrl(app: &mut App, c: char) -> Vec<Effect> {
    app.update(Msg::Key(KeyEvent::new(
        KeyCode::Char(c),
        KeyModifiers::CONTROL,
    )))
}
fn type_yes(app: &mut App) -> Vec<Effect> {
    for c in "yes".chars() {
        key(app, KeyCode::Char(c));
    }
    key(app, KeyCode::Enter)
}

#[test]
fn paid_fallback_behind_free_primary_needs_typed_yes_and_shows_the_chain_in_order() {
    let mut app = app(
        &["lab/second", "lab/third"],
        &[
            ("lab/primary", Cost::Free),
            ("lab/second", Cost::Paid),
            ("lab/third", Cost::Local),
        ],
    );
    assert!(ctrl(&mut app, 'd').is_empty(), "no request before approval");
    let text = app
        .confirmation
        .as_ref()
        .expect("confirmation")
        .text
        .clone();
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(lines[1], "1. primary \"lab/primary\" [free]");
    assert_eq!(lines[2], "2. fallback \"lab/second\" [paid]");
    assert_eq!(lines[3], "3. fallback \"lab/third\" [local]");
    assert!(lines[4].starts_with("\"lab/second\" [paid] requires typed yes"));
    // Enter without the typed word does nothing.
    assert!(key(&mut app, KeyCode::Enter).is_empty());
    let effects = type_yes(&mut app);
    let [
        Effect::Plan {
            fallbacks,
            approved: true,
            ..
        },
    ] = effects.as_slice()
    else {
        panic!("expected one approved planning effect");
    };
    let ids: Vec<_> = fallbacks.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["lab/second", "lab/third"]);
    // The approval is remembered for the exact paid entry, not for the free ones.
    assert_eq!(
        app.paid_approvals.iter().collect::<Vec<_>>(),
        ["lab/second"]
    );
}

#[test]
fn remembered_approval_for_the_primary_does_not_cover_a_fallback() {
    let catalog = [("lab/primary", Cost::Paid), ("lab/second", Cost::Unknown)];
    let mut app = app(&[], &catalog);
    assert!(ctrl(&mut app, 'g').is_empty());
    let effects = type_yes(&mut app);
    let [Effect::Plan { id, .. }] = effects.as_slice() else {
        panic!("expected a planning effect");
    };
    app.update(Msg::Planned(*id, Err("fixture complete".into())));
    key(&mut app, KeyCode::Esc);
    assert!(app.paid_approvals.contains("lab/primary"));
    // The primary alone is now remembered and proceeds.
    let effects = ctrl(&mut app, 'g');
    let [Effect::Plan { id, .. }] = effects.as_slice() else {
        panic!("remembered primary proceeds");
    };
    app.update(Msg::Planned(*id, Err("fixture complete".into())));
    key(&mut app, KeyCode::Esc);
    // Adding a fallback reopens confirmation for that exact ID only.
    app.config.plan_fallback_routes = vec!["lab/second".into()];
    assert!(ctrl(&mut app, 'g').is_empty());
    let text = app
        .confirmation
        .as_ref()
        .expect("confirmation")
        .text
        .clone();
    assert!(text.contains("1. primary \"lab/primary\" [paid]"), "{text}");
    assert!(
        text.contains("2. fallback \"lab/second\" [unknown]"),
        "{text}"
    );
    assert!(
        text.contains("\n\"lab/second\" [unknown] requires typed yes"),
        "{text}"
    );
    let effects = type_yes(&mut app);
    assert!(matches!(
        effects.as_slice(),
        [Effect::Plan { approved: true, .. }]
    ));
    assert!(app.paid_approvals.contains("lab/second"));
}

#[test]
fn fallback_missing_from_the_catalog_is_refused_by_name_at_start_and_before_a_request() {
    let mut app = app(&["lab/gone"], &[("lab/primary", Cost::Free)]);
    let refusal = "fallback route \"lab/gone\" is missing from the live catalog";
    // At start: the first catalog already reports it, as an error.
    assert_eq!(app.fallback_error.as_deref(), Some(refusal));
    assert_eq!(app.notice, refusal);
    assert!(app.notice_error);
    // Before a request: nothing is prepared and nothing awaits confirmation.
    assert!(ctrl(&mut app, 'd').is_empty());
    assert!(ctrl(&mut app, 'g').is_empty());
    assert!(app.confirmation.is_none() && app.compose.busy.is_none());
    key(&mut app, KeyCode::Esc);
    key(&mut app, KeyCode::Char('s'));
    let frame = runtime::text_frame(&app, 160, 48).unwrap();
    assert!(frame.contains("\"lab/gone\" is missing"), "{frame}");
    key(&mut app, KeyCode::Esc);
    // Once the catalog lists it, the refusal clears and the chain proceeds.
    catalog_arrives(
        &mut app,
        &[("lab/primary", Cost::Free), ("lab/gone", Cost::Free)],
    );
    assert_eq!(app.fallback_error, None);
    assert!(matches!(
        ctrl(&mut app, 'g').as_slice(),
        [Effect::Plan {
            approved: false,
            ..
        }]
    ));
}

#[test]
fn deprecated_environment_chain_passes_the_same_ui_checks() {
    let environment = hsk_sources::Environment(
        [(
            crate::composer::FALLBACK_ROUTES_ENV.to_owned(),
            "lab/paid".to_owned(),
        )]
        .into(),
    );
    let mut app = app(
        &[],
        &[("lab/primary", Cost::Free), ("lab/paid", Cost::Paid)],
    );
    app.config = app.config.clone().with_environment_fallbacks(&environment);
    assert!(ctrl(&mut app, 'd').is_empty());
    let text = app
        .confirmation
        .as_ref()
        .expect("confirmation")
        .text
        .clone();
    assert!(text.contains("2. fallback \"lab/paid\" [paid]"), "{text}");
    key(&mut app, KeyCode::Esc);
    key(&mut app, KeyCode::Char('s'));
    let frame = runtime::text_frame(&app, 160, 48).unwrap();
    assert!(
        frame.contains("HSK_PLAN_FALLBACK_ROUTES is deprecated"),
        "{frame}"
    );
    key(&mut app, KeyCode::Esc);
    // A catalog without the environment entry refuses it by name.
    catalog_arrives(&mut app, &[("lab/primary", Cost::Free)]);
    assert!(
        app.fallback_error
            .as_deref()
            .is_some_and(|e| e.contains("\"lab/paid\" is missing"))
    );
    assert!(ctrl(&mut app, 'd').is_empty() && app.confirmation.is_none());
}

fn record(served_by: &str) -> hsk_plan::RouteRecord {
    hsk_plan::RouteRecord {
        requested: "lab/primary".into(),
        chain: vec!["lab/primary".into(), "lab/second".into()],
        served_by: served_by.into(),
        served_model: None,
        failovers: vec![],
    }
}

#[test]
fn served_by_fallback_is_recorded_and_shown_in_the_needs_you_colour() {
    let catalog = [("lab/primary", Cost::Free), ("lab/second", Cost::Free)];
    let mut app = app(&["lab/second"], &catalog);
    let effects = ctrl(&mut app, 'g');
    let [Effect::Plan { id, .. }] = effects.as_slice() else {
        panic!("a free chain proceeds");
    };
    let id = *id;
    app.update(Msg::PlanRoute(id, record("lab/second")));
    app.update(Msg::Planned(
        id,
        Ok(ModelResult::Prompt("Write out.md".into())),
    ));
    assert_eq!(app.notice, "served by fallback lab/second");
    let (_, kept) = app.plan_route.as_ref().expect("route record kept");
    assert_eq!(kept.requested, "lab/primary");
    assert_eq!(kept.chain, ["lab/primary", "lab/second"]);
    assert_eq!(kept.served_by, "lab/second");
    // It stays until dismissed rather than fading like an ordinary toast.
    app.update(Msg::Tick(60_000));
    assert_eq!(app.notice, "served by fallback lab/second");
    let buffer = crate::snapshot::buffer(&app, 120, 36).unwrap();
    let needs_you = app.theme.state(ItemState::NeedsYou).fg;
    assert!(needs_you.is_some() && needs_you != app.theme.text().fg);
    let row = (0..36)
        .find(|y| {
            (0..120)
                .map(|x| buffer[(x, *y)].symbol())
                .collect::<String>()
                .contains("served by fallback lab/second")
        })
        .expect("toast row");
    let cell = (0..120)
        .find(|x| buffer[(*x, row)].symbol() == "s")
        .expect("toast text");
    assert_eq!(Some(buffer[(cell, row)].fg), needs_you);
    key(&mut app, KeyCode::Esc);
    assert!(app.notice.is_empty());
    // When the requested route serves, nothing is announced.
    let effects = ctrl(&mut app, 'g');
    let [Effect::Plan { id, .. }] = effects.as_slice() else {
        panic!("a free chain proceeds");
    };
    let id = *id;
    app.update(Msg::PlanRoute(id, record("lab/primary")));
    app.update(Msg::Planned(
        id,
        Ok(ModelResult::Prompt("Write out.md".into())),
    ));
    assert!(app.notice.is_empty() && !app.notice_is_attention());
}

#[test]
fn sources_overlay_warns_when_no_personal_private_prefixes_are_configured() {
    let mut app = app(&[], &[("lab/primary", Cost::Free)]);
    key(&mut app, KeyCode::Char('s'));
    let frame = runtime::text_frame(&app, 160, 48).unwrap();
    assert!(
        frame.contains("warning: no personal private prefixes configured"),
        "{frame}"
    );
    app.config.sources.private_prefixes = vec!["example-person".into()];
    let frame = runtime::text_frame(&app, 160, 48).unwrap();
    assert!(!frame.contains("no personal private prefixes"), "{frame}");
}

#[test]
fn loaded_config_documents_fallbacks_and_only_adds_to_private_lists() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("tui.toml");
    std::fs::write(
        &path,
        "plan_fallback_routes = ['lab/second', 'lab/third']\nexclude_profiles = ['ops']\n[sources]\nprivate_prefixes = ['Example-Person']\nexclude_boards = ['archive']\n",
    )
    .unwrap();
    let config = Config::load_with_env_default(&path, None).unwrap();
    assert_eq!(config.plan_fallback_routes, ["lab/second", "lab/third"]);
    assert_eq!(config.exclude_profiles, ["legal", "ops"]);
    assert_eq!(config.sources.exclude_boards, ["legal", "archive"]);
    assert_eq!(config.sources.hermes_exclude_profiles, ["legal"]);
    let policy = hsk_sources::Visibility::new(&config.sources);
    assert!(policy.is_private("legal-desk") && policy.is_private("example-person-notes"));
    assert_eq!(
        hsk_sources::visibility::personal_prefix_warning(&config.sources),
        None
    );
    // A first-run file carries no personal identifier and reports the missing prefixes.
    let fresh = temp.path().join("fresh/tui.toml");
    let created = Config::load_with_env_default(&fresh, None).unwrap();
    assert!(created.sources.private_prefixes.is_empty());
    assert!(created.plan_fallback_routes.is_empty());
    assert!(hsk_sources::visibility::personal_prefix_warning(&created.sources).is_some());
}
