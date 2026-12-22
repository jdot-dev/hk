use super::*;
use app::*;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use hsk_sources::{
    CommandOutput, CommandRunner, FakeCommandRunner, FakeHttpGet, FleetItem, ItemState,
    SourceError, SourceKind, SourceSnapshot,
    routes::{Cost, Route},
    runs::FakeLiveness,
};
use std::{
    fs,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

struct FixedClock(u64);
impl runtime::Clock for FixedClock {
    fn now(&self) -> u64 {
        self.0
    }
}
fn key(app: &mut App, code: KeyCode) -> Vec<Effect> {
    let effects = app.update(Msg::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    let mut rest = vec![];
    for effect in effects {
        if let Effect::SaveRoute { setting, route } = effect {
            let result = app
                .config
                .path
                .as_ref()
                .map(|p| crate::config::save_route(p, setting.name(), &route))
                .unwrap_or(Ok(()));
            rest.extend(app.update(Msg::RouteSaved(
                setting,
                route,
                result.map_err(|e| e.to_string()),
            )));
        } else {
            rest.push(effect);
        }
    }
    rest
}
fn fake_catalog() -> FakeHttpGet {
    FakeHttpGet::new([
        Ok(br#"{"data":[{"id":"mock","pricing":{"input":0}}]}"#.to_vec()),
        Ok(br#"{"data":[]}"#.to_vec()),
    ])
}
fn resolve_preparation(app: &mut App, effects: Vec<Effect>) -> Vec<Effect> {
    let mut other = vec![];
    for effect in effects {
        match effect {
            Effect::Prepare {
                id,
                purpose,
                request,
            } => {
                app.update(Msg::DispatchCosts(
                    id,
                    app.routes.iter().map(|r| (r.id.clone(), r.cost)).collect(),
                ));
                let result = request.build().map_err(|e| e.to_string());
                other.extend(app.update(Msg::Prepared(id, purpose, result)));
            }
            effect => other.push(effect),
        }
    }
    other
}
fn ctrl(app: &mut App, c: char) -> Vec<Effect> {
    let effects = app.update(Msg::Key(KeyEvent::new(
        KeyCode::Char(c),
        KeyModifiers::CONTROL,
    )));
    resolve_preparation(app, effects)
}

fn type_text(app: &mut App, text: &str) {
    for c in text.chars() {
        key(app, KeyCode::Char(c));
    }
}
fn snapshot<T>(items: Vec<T>) -> SourceSnapshot<T> {
    SourceSnapshot {
        items,
        skipped: 0,
        error: None,
        fetched_ms: 1000,
    }
}
fn config(root: &Path) -> Config {
    let mut c = Config {
        prompt_route: "mock".into(),
        plan_route: "mock".into(),
        leaf_route: "mock".into(),
        route_for_free: "mock".into(),
        route_for_local: "mock".into(),
        route_for_paid: "mock".into(),
        ..Default::default()
    };
    c.sources.runs_root = root.join("runs");
    c.sources.hermes_home = root.join("hermes");
    c.sources.codex_sessions = root.join("codex");
    c.sources.claude_projects = root.join("claude/projects");
    c.sources.omp_sessions = root.join("omp/sessions");
    c.sources.skill_dirs = vec![root.join("skills")];
    c.sources.router_key_env.clear();
    c.policy_dir = root.join("policy");
    c.env_files.clear();
    c
}
fn row(source: SourceKind, key: &str, title: &str, state: ItemState) -> FleetItem {
    FleetItem {
        key: key.into(),
        source,
        title: title.into(),
        state,
        detail: "mock / fixture".into(),
        updated_ms: 1000,
        attention: None,
        open_hint: None,
        model_evidence: None,
        parent: None,
        origin: Default::default(),
    }
}
fn routes(app: &mut App, cost: Cost) {
    app.update(Msg::Snapshot(
        Source::Routes,
        Snapshot::Routes(snapshot(vec![Route {
            output_modalities: None,
            base_url: app.config.sources.router_url.clone(),
            api_key_env: None,
            id: "mock".into(),
            group: "alias".into(),
            context_length: Some(8192),
            cost,
        }])),
    ));
}
fn fixture(root: &Path) -> (Config, runtime::Backends) {
    let c = config(root);
    let run = c.sources.runs_root.join("demo");
    fs::create_dir_all(run.join("tasks/research")).unwrap();
    fs::write(run.join("run.jsonl"), "{\"type\":\"run_started\",\"run_id\":\"demo\",\"tasks\":1,\"concurrency\":1,\"mode\":\"inproc\",\"ts\":\"2026-11-26T00:00:00Z\"}\n{\"type\":\"task_started\",\"task_id\":\"research\",\"attempt\":1}\n").unwrap();
    fs::write(
        run.join("tasks/research/events.jsonl"),
        "{\"type\":\"model_response\",\"turn\":1,\"finish_reason\":\"stop\"}\n",
    )
    .unwrap();
    fs::write(
        run.join("tasks/research/result.json"),
        r#"{"final_text":"Evidence-backed result"}"#,
    )
    .unwrap();
    fs::write(
        run.join("tasks/research/receipt.json"),
        r#"{"schema":"hsk.receipt.v1","status":"done"}"#,
    )
    .unwrap();
    fs::write(
        run.join("tasks/research/worker.log"),
        "finished fixture worker\n",
    )
    .unwrap();
    let dag = c
        .sources
        .hermes_home
        .join("profiles/general/omh/runtime/dag/demo");
    fs::create_dir_all(&dag).unwrap();
    fs::write(
        c.sources.hermes_home.join("profiles/general/config.yaml"),
        "model: mock\n",
    )
    .unwrap();
    for name in ["legal", "excluded"] {
        let path = c.sources.hermes_home.join(format!("profiles/{name}"));
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("config.yaml"), "model: mock").unwrap();
    }
    fs::write(dag.join("graph.json"), r#"{"name":"Review DAG","goal":"fixture","nodes":[{"id":"a","label":"DAG research","attempts":[],"depends_on":[] }]}"#).unwrap();
    fs::create_dir_all(c.sources.codex_sessions.join("2026/11/26")).unwrap();
    fs::write(c.sources.codex_sessions.join("2026/11/26/rollout-demo.jsonl"), "{\"type\":\"session_meta\",\"payload\":{\"id\":\"codex-fixture\",\"cwd\":\"/fixture/project\"}}\n{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"rate_limits\":{\"primary\":{\"used_percent\":42}}}}\n").unwrap();
    fs::create_dir_all(c.sources.skill_dirs[0].join("review")).unwrap();
    fs::write(c.sources.skill_dirs[0].join("review/SKILL.md"), "---\nname: review\ndescription: Check claims against evidence\n---\nDo not read this body\n").unwrap();
    struct Commands;
    impl CommandRunner for Commands {
        fn run(
            &self,
            program: &str,
            _: &[&str],
            _: Duration,
        ) -> Result<CommandOutput, SourceError> {
            Ok(CommandOutput {
                status: 0,
                stdout: if program == "tmux" {
                    b"dev:0.0|Developer pane|editor|123|1795651200\n".to_vec()
                } else {
                    br#"[{"id":"card-1","title":"Review findings","status":"review"}]"#.to_vec()
                },
                stderr: vec![],
            })
        }
    }
    let b = runtime::Backends { executable: None, environment: Default::default(), commands: Arc::new(Commands), http: Arc::new(FakeHttpGet::new([Ok(br#"{"data":[{"id":"mock","pricing":{"input":0}},{"id":"paid/reasoner","pricing":{"input":1}}]}"#.to_vec()),Ok(br#"{"data":[]}"#.to_vec())])), liveness: Arc::new(FakeLiveness::default()), clock: Arc::new(FixedClock(1795651200000)) };
    (c, b)
}
fn populated(root: &Path) -> App {
    let (mut c, b) = fixture(root);
    c.sources.exclude_boards.push("excluded".into());
    let mut app = App::new(c.clone(), root.into(), 1795651200000);
    for source in Source::ALL {
        for msg in runtime::Reader::new(source, &c).tick(&c, &b) {
            app.update(msg);
        }
    }
    app
}
#[test]
fn fleet_sources_attention_stale_filter_evidence_and_resize() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = populated(temp.path());
    assert_eq!(
        app.visible.first().unwrap().attention.as_deref(),
        Some("review required")
    );
    let died = app
        .visible
        .iter()
        .find(|i| i.attention.as_deref() == Some("supervisor died"))
        .unwrap();
    assert_eq!(app.group_name(died), "failed / blocked");
    for kind in [
        SourceKind::HskRun,
        SourceKind::HskTask,
        SourceKind::Tmux,
        SourceKind::Kanban,
        SourceKind::Codex,
        SourceKind::OmhDag,
    ] {
        assert!(app.visible.iter().any(|i| i.source == kind), "{kind:?}");
    }
    assert_eq!(
        app.quota.status.sample.as_ref().map(|s| s.used_percent),
        Some(42.0)
    );
    assert!(
        !app.profiles
            .iter()
            .any(|p| ["legal", "excluded"].contains(&p.name.as_str()))
    );
    let before = app.visible.len();
    app.update(Msg::Snapshot(
        Source::Tmux,
        Snapshot::Fleet(SourceSnapshot {
            error: Some("fixture timeout".into()),
            fetched_ms: 2000,
            ..Default::default()
        }),
    ));
    assert_eq!(app.visible.len(), before);
    let frame = runtime::text_frame(&app, 120, 36).unwrap();
    assert!(frame.contains("stale"));
    key(&mut app, KeyCode::Char('s'));
    let status = runtime::text_frame(&app, 120, 36).unwrap();
    assert!(status.contains("fixture timeout") && status.contains("age"));
    key(&mut app, KeyCode::Esc);
    assert!(frame.contains("supervisor died"));
    key(&mut app, KeyCode::Char('/'));
    type_text(&mut app, "research");
    key(&mut app, KeyCode::Enter);
    let item = app
        .visible
        .iter()
        .find(|i| i.source == SourceKind::HskTask)
        .unwrap()
        .clone();
    while app.visible[app.selected].key != item.key {
        key(&mut app, KeyCode::Down);
    }
    app.update(Msg::Details(item.key.clone(), runtime::detail(&item, 1000)));
    let frame = runtime::text_frame(&app, 120, 36).unwrap();
    assert!(frame.contains("model_response"));
    assert!(frame.contains("Evidence-backed result"));
    assert!(frame.contains("hsk.receipt.v1"));
    assert!(frame.contains("finished fixture worker"));
    for size in [(80, 24), (200, 60), (1, 1)] {
        for screen in ['1', '2', '3', '4'] {
            key(&mut app, KeyCode::Char(screen));
            assert!(runtime::text_frame(&app, size.0, size.1).is_ok());
        }
    }
}
fn dag() -> hsk_plan::DagDraft {
    serde_json::from_value(serde_json::json!({"nodes":[{"id":"research","title":"Research","prompt":"Read inputs and write research.md","depends_on":[],"tools":["read_file","write_file"],"suggested_cost":"free"},{"id":"assemble","title":"Assemble","prompt":"Use research and write report.md","depends_on":["research"],"tools":["read_file","write_file"],"suggested_cost":"free"}]})).unwrap()
}
async fn complete_plan(app: &mut App, effect: Effect) {
    if let Effect::Plan {
        id,
        dag,
        route,
        fallbacks,
        intent,
        context,
        approved,
    } = effect
    {
        let result = runtime::plan(
            app.config.clone(),
            Default::default(),
            crate::composer::PlanRequest {
                dag,
                route,
                fallbacks,
                intent,
                context,
                approved,
                deadline: None,
            },
        )
        .await;
        let result = match result {
            Ok((result, record)) => {
                app.update(Msg::PlanRoute(id, record));
                Ok(result)
            }
            Err(error) => Err(error),
        };
        let effects = app.update(Msg::Planned(id, result));
        resolve_preparation(app, effects);
    } else {
        panic!("expected planning effect")
    }
}
#[tokio::test]
async fn compose_mock_flow_retrieval_generate_plan_preview_free_paid_dispatch() {
    let temp = tempfile::tempdir().unwrap();
    let prompt_mock = hsk_mock::MockServer::start(hsk_mock::MockConfig { default_answer: "## Goal\nResearch fixtures\n## Inputs\nReference snippets\n## Steps\nRead then write\n## Output file\nreport.md\n## Acceptance check\nRead result\n## Limits\nFile tools only".into(), ..Default::default() }).await.unwrap();
    let mut c = config(temp.path());
    c.sources.router_url = prompt_mock.base_url().into();
    c.leaf_route = "mock".into();
    let mut app = App::new(c, temp.path().into(), 1000);
    routes(&mut app, Cost::Free);
    key(&mut app, KeyCode::Char('2'));
    key(&mut app, KeyCode::Enter);
    type_text(&mut app, "Build a report from the selected references");
    key(&mut app, KeyCode::Esc);
    // Reach query via the same focus keys used by the terminal.
    for _ in 0..6 {
        key(&mut app, KeyCode::Tab);
    }
    key(&mut app, KeyCode::Enter);
    type_text(&mut app, "kernel notes");
    key(&mut app, KeyCode::Esc);
    key(&mut app, KeyCode::Tab);
    key(&mut app, KeyCode::Enter);
    type_text(&mut app, "notes");
    key(&mut app, KeyCode::Esc);
    let runner = FakeCommandRunner::new([Ok(CommandOutput { status: 0, stdout: br#"[{"docid":"one","title":"Design","snippet":"Typed events are evidence"},{"docid":"two","title":"Plan","snippet":"Dependencies must finish"}]"#.to_vec(), stderr: vec![] })]);
    let effect = ctrl(&mut app, 'r').pop().unwrap();
    if let Effect::Retrieve {
        id,
        query,
        collection,
    } = effect
    {
        let snapshot = hsk_sources::retrieval::RetrievalReader::default().search(
            &runner,
            &app.config.sources,
            &query,
            Some(&collection),
            1000,
        );
        app.update(Msg::Retrieved(id, collection, snapshot));
    } else {
        panic!();
    }
    assert_eq!(
        runner.calls()[0].args,
        [
            "search",
            "kernel notes",
            "-n",
            "10",
            "--json",
            "-c",
            "notes"
        ]
    );
    key(&mut app, KeyCode::Char(' '));
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Char(' '));
    assert_eq!(app.context().snippets.len(), 2);
    let effect = ctrl(&mut app, 'g').pop().unwrap();
    complete_plan(&mut app, effect).await;
    assert!(app.compose.generated.contains("## Acceptance check"));
    assert_eq!(prompt_mock.stats().requests_total, 1);
    let dag_mock = hsk_mock::MockServer::start(hsk_mock::MockConfig {
        default_answer: serde_json::to_string(&dag()).unwrap(),
        ..Default::default()
    })
    .await
    .unwrap();
    app.config.sources.router_url = dag_mock.base_url().into();
    routes(&mut app, Cost::Free);
    let effect = ctrl(&mut app, 'd').pop().unwrap();
    complete_plan(&mut app, effect).await;
    let specs = app.specs().unwrap();
    assert_eq!(specs[1].depends_on, ["research"]);
    for s in &specs {
        s.validate().unwrap();
        assert!(s.prompt.contains("Dependencies must finish"));
    }
    assert!(app.compose.preview.as_ref().unwrap().contains("depends_on"));
    ctrl(&mut app, 'x');
    let c = app.confirmation.as_ref().unwrap();
    assert!(c.text.contains("mock [free]"));
    assert!(
        c.text
            .contains("2 snippets from notes will be sent to mock")
    );
    assert!(!c.needs_yes);
    let effect = key(&mut app, KeyCode::Enter).pop().unwrap();
    let launcher = RecordingLauncher::default();
    if let Effect::Dispatch {
        specs,
        target,
        now,
        yes_paid,
    } = effect
    {
        let l = dispatch::dispatch(
            Path::new("/fixture/hsk"),
            &app.config.sources.runs_root,
            &specs,
            &target,
            2,
            now,
            &launcher,
            &fake_catalog(),
            &app.config.sources,
            yes_paid,
        )
        .unwrap();
        assert!(l.run_dir.join("input/assemble.json").is_file());
        let record: dispatch::Launch =
            serde_json::from_slice(&fs::read(l.run_dir.join("launch.json")).unwrap()).unwrap();
        assert_eq!(record.args, l.args);
        assert_eq!(&l.args[..4], ["--detach", "run", "--mode", "subprocess"]);
        app.update(Msg::Launched(Ok(l)));
    } else {
        panic!();
    }
    routes(&mut app, Cost::Paid);
    ctrl(&mut app, 'x');
    assert!(
        app.confirmation
            .as_ref()
            .unwrap()
            .text
            .contains("mock [paid]")
    );
    assert!(key(&mut app, KeyCode::Enter).is_empty());
    type_text(&mut app, "ye");
    assert!(key(&mut app, KeyCode::Enter).is_empty());
    type_text(&mut app, "s");
    assert!(matches!(
        key(&mut app, KeyCode::Enter).pop(),
        Some(Effect::Dispatch { .. })
    ));
}
#[derive(Default)]
struct RecordingLauncher(Mutex<Vec<dispatch::Launch>>);
impl dispatch::Launcher for RecordingLauncher {
    fn launch(&self, launch: &dispatch::Launch) -> Result<u32, Error> {
        self.0.lock().unwrap().push(launch.clone());
        Ok(123)
    }
}
#[test]
fn confirmation_all_costs_context_and_hermes_profile_command() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = populated(temp.path());
    key(&mut app, KeyCode::Char('2'));
    key(&mut app, KeyCode::Enter);
    type_text(&mut app, "Review fixtures");
    key(&mut app, KeyCode::Esc);
    app.compose.route = "mock".into();
    for (cost, needs_yes) in [
        (Cost::Free, false),
        (Cost::Local, false),
        (Cost::Paid, true),
        (Cost::Unknown, true),
    ] {
        routes(&mut app, cost);
        ctrl(&mut app, 'x');
        assert_eq!(app.confirmation.as_ref().unwrap().needs_yes, needs_yes);
        key(&mut app, KeyCode::Esc);
    }
    app.compose.target = dispatch::Target::Hermes {
        profile: "legal".into(),
        provider: None,
        model: None,
    };
    ctrl(&mut app, 'x');
    assert!(app.confirmation.is_none());
    app.compose.target = dispatch::Target::Hermes {
        profile: "general".into(),
        provider: None,
        model: None,
    };
    app.compose.provider = "catalog".into();
    ctrl(&mut app, 'x');
    type_text(&mut app, "yes");
    if let Some(Effect::Dispatch {
        specs,
        target,
        now,
        yes_paid,
    }) = key(&mut app, KeyCode::Enter).pop()
    {
        let l = dispatch::dispatch(
            Path::new("/fixture/hsk"),
            &app.config.sources.runs_root,
            &specs,
            &target,
            1,
            now,
            &RecordingLauncher::default(),
            &fake_catalog(),
            &app.config.sources,
            yes_paid,
        )
        .unwrap();
        assert_eq!(
            &l.args[..6],
            [
                "--detach",
                "hermes",
                "--profile",
                "general",
                "--provider",
                "custom"
            ]
        );
        assert!(!l.args.iter().any(|s| s == "--mode"));
    } else {
        panic!();
    }
}
#[tokio::test]
async fn invalid_plan_errors_and_cancelled_late_response_preserve_compose() {
    let temp = tempfile::tempdir().unwrap();
    let mut c = config(temp.path());
    let mock = hsk_mock::MockServer::start(hsk_mock::MockConfig {
        default_answer: r#"{"nodes":[]}"#.into(),
        ..Default::default()
    })
    .await
    .unwrap();
    c.sources.router_url = mock.base_url().into();
    let mut app = App::new(c, temp.path().into(), 1000);
    routes(&mut app, Cost::Free);
    key(&mut app, KeyCode::Char('2'));
    key(&mut app, KeyCode::Enter);
    type_text(&mut app, "Make a plan");
    key(&mut app, KeyCode::Esc);
    let effect = ctrl(&mut app, 'd').pop().unwrap();
    complete_plan(&mut app, effect).await;
    assert!(app.notice.contains("node count"));
    assert!(
        runtime::text_frame(&app, 200, 60)
            .unwrap()
            .contains("node count")
    );
    let effect = ctrl(&mut app, 'g').pop().unwrap();
    let id = match effect {
        Effect::Plan { id, .. } => id,
        _ => panic!(),
    };
    app.update(Msg::Tick(1200));
    assert!(
        runtime::text_frame(&app, 120, 36)
            .unwrap()
            .contains("generating prompt")
    );
    key(&mut app, KeyCode::Char('1'));
    key(&mut app, KeyCode::Char('2'));
    assert_eq!(app.compose.intent, "Make a plan");
    assert!(matches!(
        key(&mut app, KeyCode::Esc).pop(),
        Some(Effect::CancelModel)
    ));
    app.update(Msg::Planned(id, Ok(ModelResult::Prompt("late".into()))));
    assert!(app.compose.generated.is_empty());
}
#[test]
fn cancel_checks_identity_before_signal_and_never_signals_groups() {
    struct Signal(Mutex<Vec<u32>>);
    impl dispatch::Signaller for Signal {
        fn terminate(&self, pid: u32) -> Result<(), Error> {
            self.0.lock().unwrap().push(pid);
            Ok(())
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let signal = Signal(Mutex::new(vec![]));
    fs::write(
        temp.path().join("supervisor.pid"),
        r#"{"pid":1234,"start_time":55}"#,
    )
    .unwrap();
    let live = FakeLiveness {
        alive: [(1234, 55)].into_iter().collect(),
    };
    dispatch::cancel_run(temp.path(), &live, &signal).unwrap();
    assert_eq!(*signal.0.lock().unwrap(), [1234]);
    let reused = FakeLiveness {
        alive: [(1234, 56)].into_iter().collect(),
    };
    assert!(dispatch::cancel_run(temp.path(), &reused, &signal).is_err());
    assert_eq!(signal.0.lock().unwrap().len(), 1);
    for pid in [0, 1] {
        fs::write(temp.path().join("supervisor.pid"), format!("{pid} 55")).unwrap();
        let alive = FakeLiveness {
            alive: [(pid, 55)].into(),
        };
        assert!(dispatch::cancel_run(temp.path(), &alive, &signal).is_err());
        assert_eq!(*signal.0.lock().unwrap(), [1234]);
    }
}
#[test]
fn config_create_reread_synthetic_env_parser() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("hsk/tui.toml");
    fs::create_dir_all(temp.path().join("environment.d")).unwrap();
    let env = temp.path().join("environment.d/omniroute.conf");
    fs::write(
        &env,
        "FIXTURE_KEY='dummy-value'\n# comment\nOTHER=hello=world\n",
    )
    .unwrap();
    let a = Config::load_with_env_default(&path, Some(env.clone())).unwrap();
    let b = Config::load(&path, RuntimeConfig::default()).unwrap();
    assert_eq!(toml::to_string(&a).unwrap(), toml::to_string(&b).unwrap());
    assert_eq!(a.env_files, [env]);
    assert_eq!(a.sources.tmux_interval_secs, 3);
    assert_eq!(a.sources.kanban_interval_secs, 120);
    assert_eq!(a.sources.dag_interval_secs, 30);
    let values = config::Environment::load(&a.env_files).unwrap();
    assert_eq!(values.0["FIXTURE_KEY"], "dummy-value");
    assert_eq!(values.0["OTHER"], "hello=world");
    let mut app = App::new(a, temp.path().into(), 0);
    for screen in ['1', '2', '3', '4'] {
        key(&mut app, KeyCode::Char(screen));
        assert!(
            !runtime::text_frame(&app, 120, 36)
                .unwrap()
                .contains("dummy-value")
        );
    }
    assert!(!fs::read_to_string(path).unwrap().contains("dummy-value"));
    fs::write(&app.config.env_files[0], "BAD KEY=dummy-value").unwrap();
    assert_eq!(
        config::Environment::load(&app.config.env_files)
            .err()
            .unwrap()
            .to_string(),
        "invalid TUI configuration"
    );
}
#[test]
fn terminal_guard_restores_on_panic_and_normal_return() {
    struct Restore(AtomicUsize);
    impl terminal::Restore for Restore {
        fn restore(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let restore = Arc::new(Restore(AtomicUsize::new(0)));
    let r = restore.clone();
    let result = std::panic::catch_unwind(move || {
        let _guard = terminal::Guard::new(r);
        panic!("fixture panic");
    });
    assert!(result.is_err());
    assert_eq!(restore.0.load(Ordering::SeqCst), 1);
    {
        let _guard = terminal::Guard::new(restore.clone());
    }
    assert_eq!(restore.0.load(Ordering::SeqCst), 2);
}
#[tokio::test]
async fn once_uses_fakes_and_injected_clock() {
    let temp = tempfile::tempdir().unwrap();
    let (c, b) = fixture(temp.path());
    let output = runtime::once(c, b, temp.path().into()).await.unwrap();
    assert!(output.contains("Fleet"));
    assert!(output.contains("Developer pane"), "{output}");
    assert!(output.contains("project"));
    assert!(output.contains("Review DAG"));
    assert!(output.contains("cx 42%"), "{output}");
}
#[test]
fn successful_snapshot_replaces_items_and_routes_pin_before_scroll() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = App::new(config(temp.path()), temp.path().into(), 0);
    app.update(Msg::Snapshot(
        Source::Tmux,
        Snapshot::Fleet(snapshot(vec![row(
            SourceKind::Tmux,
            "tmux:a",
            "Old",
            ItemState::Running,
        )])),
    ));
    app.update(Msg::Snapshot(
        Source::Tmux,
        Snapshot::Fleet(snapshot(vec![])),
    ));
    assert!(app.visible.is_empty());
    routes(&mut app, Cost::Free);
    key(&mut app, KeyCode::Char('3'));
    key(&mut app, KeyCode::Enter);
    assert_eq!(app.compose.route, "mock");
    assert_eq!(app.config.sources.pinned_routes, ["mock"]);
}
#[test]
fn renders_for_report() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = populated(temp.path());
    // Replace fixture paths in output for a stable, readable report; all I/O remains in tempdir.
    let fleet = runtime::text_frame(&app, 120, 36)
        .unwrap()
        .replace(&temp.path().display().to_string(), "/fixture");
    key(&mut app, KeyCode::Char('2'));
    app.compose.intent = "Produce an evidence-backed report".into();
    app.compose.workdir = "/fixture/project".into();
    app.compose.route = "mock".into();
    app.compose.draft = Some(dag());
    let compose = runtime::text_frame(&app, 120, 36).unwrap();
    key(&mut app, KeyCode::Char('3'));
    let routes = runtime::text_frame(&app, 120, 36).unwrap();
    if let Ok(dir) = std::env::var("HSK_TUI_RENDER_DIR") {
        fs::create_dir_all(&dir).unwrap();
        for (name, text) in [("fleet", fleet), ("compose", compose), ("routes", routes)] {
            fs::write(Path::new(&dir).join(format!("{name}.txt")), text).unwrap();
        }
    }
}
#[test]
#[ignore = "release-mode frame timing; run explicitly with --release --ignored --nocapture"]
fn routes_5000_filter_render_under_16ms() {
    assert!(
        !std::hint::black_box(cfg!(debug_assertions)),
        "run with --release"
    );
    let temp = tempfile::tempdir().unwrap();
    let mut c = config(temp.path());
    c.sources.pinned_routes = vec!["provider/model-04999".into()];
    let mut app = App::new(c, temp.path().into(), 0);
    app.update(Msg::Snapshot(
        Source::Routes,
        Snapshot::Routes(snapshot(
            (0..5000)
                .map(|i| Route {
                    output_modalities: None,
                    base_url: "http://127.0.0.1:20128/v1".into(),
                    api_key_env: None,
                    id: format!("provider/model-{i:05}"),
                    group: "provider".into(),
                    context_length: Some(128000),
                    cost: Cost::Free,
                })
                .collect(),
        )),
    ));
    key(&mut app, KeyCode::Char('3'));
    assert_eq!(app.routes[app.route_indices[0]].id, "provider/model-04999");
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 36)).unwrap();
    let mut worst = Duration::ZERO;
    for _ in 0..100 {
        let start = Instant::now();
        key(&mut app, KeyCode::Char('/'));
        type_text(&mut app, "049");
        terminal.draw(|f| render::draw(f, &app)).unwrap();
        worst = worst.max(start.elapsed());
        for _ in 0..3 {
            key(&mut app, KeyCode::Backspace);
        }
        key(&mut app, KeyCode::Esc);
    }
    println!("5,000 routes: filter input + 120x36 render worst frame = {worst:?}");
    assert!(worst < Duration::from_millis(16));
}

#[test]
fn preview_is_invalidated_when_attached_context_or_route_changes() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = populated(temp.path());
    key(&mut app, KeyCode::Char('2'));
    key(&mut app, KeyCode::Enter);
    type_text(&mut app, "Use the selected evidence");
    key(&mut app, KeyCode::Esc);
    let id = match ctrl(&mut app, 'r').pop().unwrap() {
        Effect::Retrieve { id, .. } => id,
        _ => panic!(),
    };
    app.update(Msg::Retrieved(
        id,
        "notes".into(),
        snapshot(vec![hsk_sources::retrieval::Snippet {
            docid: "reference".into(),
            score: 1.0,
            file: "notes.md".into(),
            line: Some(1),
            title: "Reference".into(),
            snippet: "Fixture context".into(),
        }]),
    ));
    ctrl(&mut app, 'p');
    assert!(
        !app.compose
            .preview
            .as_ref()
            .unwrap()
            .contains("Fixture context")
    );
    key(&mut app, KeyCode::Char(' '));
    assert!(app.compose.preview.is_none());
    ctrl(&mut app, 'p');
    assert!(
        app.compose
            .preview
            .as_ref()
            .unwrap()
            .contains("Fixture context")
    );
    key(&mut app, KeyCode::Tab);
    key(&mut app, KeyCode::Char(' '));
    assert!(app.compose.preview.is_none());
    ctrl(&mut app, 'p');
    let mut skills = app.skills.clone();
    skills[0].description = "Updated reference description".into();
    app.update(Msg::Snapshot(
        Source::Skills,
        Snapshot::Skills(snapshot(skills)),
    ));
    assert!(app.compose.preview.is_none());
    ctrl(&mut app, 'p');
    assert!(
        app.compose
            .preview
            .as_ref()
            .unwrap()
            .contains("Updated reference description")
    );
    key(&mut app, KeyCode::Char('3'));
    key(&mut app, KeyCode::Enter);
    assert!(app.compose.preview.is_none());
}

#[test]
fn input_loop_emits_validation_job_and_discards_changed_or_cancelled_previews() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = App::new(config(temp.path()), temp.path().join("missing"), 0);
    routes(&mut app, Cost::Free);
    key(&mut app, KeyCode::Char('2'));
    key(&mut app, KeyCode::Enter);
    type_text(&mut app, "Validate outside the screen loop");
    key(&mut app, KeyCode::Esc);
    let effects = app.update(Msg::Key(KeyEvent::new(
        KeyCode::Char('p'),
        KeyModifiers::CONTROL,
    )));
    assert!(
        app.notice.is_empty(),
        "the input loop must not stat the missing directory"
    );
    assert!(app.compose.busy.is_some());
    assert!(
        runtime::text_frame(&app, 120, 36)
            .unwrap()
            .contains("validating specs")
    );
    resolve_preparation(&mut app, effects);
    assert!(app.notice.contains("workdir"));
    app.compose.workdir = temp.path().to_string_lossy().into_owned();
    for change_route in [false, true] {
        let effects = app.update(Msg::Key(KeyEvent::new(
            KeyCode::Char('p'),
            KeyModifiers::CONTROL,
        )));
        if change_route {
            key(&mut app, KeyCode::Char('3'));
            key(&mut app, KeyCode::Enter);
        } else {
            key(&mut app, KeyCode::Esc);
        }
        resolve_preparation(&mut app, effects);
        assert!(
            app.compose.preview.is_none(),
            "late validation must not restore stale JSON"
        );
        key(&mut app, KeyCode::Char('2'));
    }
}

#[test]
fn routes_default_unset_and_legacy_invalid() {
    let c = Config::default();
    assert!(c.prompt_route.is_empty() && c.plan_route.is_empty() && c.leaf_route.is_empty());
    let mut app = App::new(
        Config {
            leaf_route: "free".into(),
            ..c
        },
        "/tmp".into(),
        1000,
    );
    routes(&mut app, Cost::Free);
    assert!(app.compose.route.is_empty());
    assert!(app.notice_error && app.notice.contains("free"));
}
#[test]
fn old_fleet_hidden_and_attention_recent_only() {
    let now = 10 * 86400000;
    let mut app = App::new(Config::default(), "/tmp".into(), now);
    let mut ancient = row(SourceKind::OmhDag, "dags:old", "old", ItemState::Failed);
    ancient.updated_ms = 1;
    let mut recent = row(
        SourceKind::OmhDag,
        "dags:recent",
        "recent",
        ItemState::Running,
    );
    recent.updated_ms = now;
    let mut yesterday = row(
        SourceKind::Kanban,
        "kanban:old",
        "yesterday",
        ItemState::NeedsYou,
    );
    yesterday.updated_ms = now - 2 * 86400000;
    app.update(Msg::Snapshot(
        Source::Dags,
        Snapshot::Fleet(snapshot(vec![ancient, recent])),
    ));
    app.update(Msg::Snapshot(
        Source::Kanban,
        Snapshot::Fleet(snapshot(vec![yesterday])),
    ));
    assert!(!app.visible.iter().any(|i| i.key == "dags:old"));
    assert_eq!(app.visible[0].key, "kanban:old");
    assert!(!app.needs_attention(&app.visible[0]));
    assert_eq!(app.group_name(&app.visible[0]), "needs you");
}
#[test]
fn zero_source_count_visible_in_overlay() {
    let mut app = App::new(
        Config {
            enabled_sources: vec!["kanban".into()],
            ..Default::default()
        },
        "/tmp".into(),
        1000,
    );
    app.update(Msg::Snapshot(
        Source::Kanban,
        Snapshot::Fleet(snapshot(vec![])),
    ));
    key(&mut app, KeyCode::Char('s'));
    assert!(
        runtime::text_frame(&app, 120, 36)
            .unwrap()
            .contains("kanban: 0")
    );
}

#[test]
fn unset_picker_persists_each_exact_setting_preserving_file() {
    use crate::config::RouteSetting;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("tui.toml");
    let original = "# keep this comment\ncustom = 'untouched'\nconcurrency = 7\n[sources]\nboards = ['fixture']\n";
    fs::write(&path, original).unwrap();
    let c = Config::load_with_env_default(&path, None).unwrap();
    let mut app = App::new(c, temp.path().into(), 1000);
    routes(&mut app, Cost::Free);
    app.screen = Screen::Compose;
    app.compose.intent = "test task".into();
    for (setting, action) in [
        (RouteSetting::Prompt, 'g'),
        (RouteSetting::Plan, 'd'),
        (RouteSetting::Leaf, 'p'),
    ] {
        assert!(ctrl(&mut app, action).is_empty());
        assert!(app.screen == Screen::Catalogs);
        assert_eq!(app.route_setting, Some(setting));
        key(&mut app, KeyCode::Enter);
        let loaded = Config::load_with_env_default(&path, None).unwrap();
        assert_eq!(setting.get(&loaded), "mock");
    }
    app.compose.draft = Some(dag());
    for (setting, cost) in [
        (RouteSetting::Free, hsk_plan::SuggestedCost::Free),
        (RouteSetting::Local, hsk_plan::SuggestedCost::Local),
        (RouteSetting::Paid, hsk_plan::SuggestedCost::Paid),
    ] {
        for node in &mut app.compose.draft.as_mut().unwrap().nodes {
            node.suggested_cost = cost;
        }
        ctrl(&mut app, 'p');
        assert_eq!(app.route_setting, Some(setting));
        key(&mut app, KeyCode::Enter);
        assert_eq!(
            setting.get(&Config::load_with_env_default(&path, None).unwrap()),
            "mock"
        );
    }
    let saved = fs::read_to_string(path).unwrap();
    assert!(
        saved.contains("# keep this comment")
            && saved.contains("custom = 'untouched'")
            && saved.contains("boards = ['fixture']")
    );
    assert_eq!(app.config.concurrency, 7);
}
#[test]
fn all_configured_ids_checked_on_refresh_and_f5() {
    use crate::config::RouteSetting;
    let mut c = Config::default();
    for setting in RouteSetting::ALL {
        setting.set(
            &mut c,
            if setting == RouteSetting::Leaf {
                "free"
            } else {
                "missing/exact-id"
            }
            .into(),
        );
    }
    let mut app = App::new(c, "/tmp".into(), 1000);
    routes(&mut app, Cost::Free);
    assert!(
        RouteSetting::ALL
            .iter()
            .all(|s| s.get(&app.config).is_empty())
    );
    assert_eq!(
        app.route_errors.len(),
        crate::config::RouteSetting::ALL.len()
    );
    assert!(app.notice_error);
    key(&mut app, KeyCode::Esc);
    key(&mut app, KeyCode::Char('s'));
    assert!(
        runtime::text_frame(&app, 120, 36)
            .unwrap()
            .contains("missing/exact-id")
    );
    key(&mut app, KeyCode::Esc);
    app.config.prompt_route = "mock".into();
    assert!(matches!(
        key(&mut app, KeyCode::F(5)).as_slice(),
        [Effect::Refresh]
    ));
    app.update(Msg::Snapshot(
        Source::Routes,
        Snapshot::Routes(snapshot(vec![])),
    ));
    assert!(app.config.prompt_route.is_empty());
}
#[test]
fn specs_every_composer_path_uses_catalog_routes() {
    use hsk_plan::SuggestedCost;
    let temp = tempfile::tempdir().unwrap();
    let mut c = config(temp.path());
    c.leaf_route = "remote/zero".into();
    c.route_for_free = "remote/zero".into();
    c.route_for_local = "on-device".into();
    c.route_for_paid = "remote/premium".into();
    let mut app = App::new(c, temp.path().into(), 1000);
    let catalog = vec![
        Route {
            output_modalities: None,
            id: "remote/zero".into(),
            group: "remote".into(),
            base_url: "http://router/v1".into(),
            api_key_env: Some("ROUTER_KEY".into()),
            context_length: None,
            cost: Cost::Free,
        },
        Route {
            output_modalities: None,
            id: "on-device".into(),
            group: "llama-swap".into(),
            base_url: "http://local/v1".into(),
            api_key_env: Some("LOCAL_KEY".into()),
            context_length: None,
            cost: Cost::Local,
        },
        Route {
            output_modalities: None,
            id: "remote/premium".into(),
            group: "remote".into(),
            base_url: "http://router/v1".into(),
            api_key_env: Some("PAID_KEY".into()),
            context_length: None,
            cost: Cost::Paid,
        },
    ];
    app.update(Msg::Snapshot(
        Source::Routes,
        Snapshot::Routes(snapshot(catalog.clone())),
    ));
    app.compose.intent = "intent".into();
    for generated in ["", "generated prompt"] {
        app.compose.generated = generated.into();
        for target in [
            dispatch::Target::Leaf,
            dispatch::Target::Hermes {
                profile: "fixture".into(),
                provider: None,
                model: None,
            },
        ] {
            app.compose.provider = if matches!(target, dispatch::Target::Hermes { .. }) {
                "catalog".into()
            } else {
                String::new()
            };
            app.compose.target = target;
            for spec in app.specs().unwrap() {
                assert_eq!(spec.route, catalog[0].model_route());
            }
        }
    }
    let mut draft = dag();
    draft.nodes[0].suggested_cost = SuggestedCost::Local;
    draft.nodes[1].suggested_cost = SuggestedCost::Paid;
    let mut extra = draft.nodes[0].clone();
    extra.id = "free_node".into();
    extra.suggested_cost = SuggestedCost::Free;
    draft.nodes.push(extra);
    app.compose.draft = Some(draft);
    let specs = app.specs().unwrap();
    for spec in &specs {
        assert!(catalog.iter().any(|r| r.model_route() == spec.route));
    }
    assert_eq!(specs[0].route, catalog[1].model_route());
    assert_eq!(specs[1].route, catalog[2].model_route());
    assert_eq!(specs[2].route, catalog[0].model_route());
    for bad in ["free", "local", "paid", "unknown", ""] {
        app.config.route_for_local = bad.into();
        assert!(app.specs().is_err());
    }
}
#[test]
fn dispatch_refuses_fresh_missing_or_failed_catalog_without_writes() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = App::new(config(temp.path()), temp.path().into(), 1000);
    routes(&mut app, Cost::Free);
    app.compose.intent = "test".into();
    let specs = app.specs().unwrap();
    let launcher = RecordingLauncher::default();
    for http in [
        FakeHttpGet::new([
            Ok(br#"{"data":[]}"#.to_vec()),
            Ok(br#"{"data":[]}"#.to_vec()),
        ]),
        FakeHttpGet::new([Err(SourceError::Timeout)]),
    ] {
        let e = dispatch::dispatch(
            Path::new("/fake/hsk"),
            &app.config.sources.runs_root,
            &specs,
            &dispatch::Target::Leaf,
            1,
            1000,
            &launcher,
            &http,
            &app.config.sources,
            true,
        )
        .unwrap_err();
        assert!(e.to_string().contains("mock") || e.to_string().contains("timed out"));
        assert!(launcher.0.lock().unwrap().is_empty());
        assert!(!app.config.sources.runs_root.exists());
    }
}
#[test]
fn picker_probe_cached_and_mismatch_uses_attention_colour() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = App::new(config(temp.path()), temp.path().into(), 1000);
    routes(&mut app, Cost::Free);
    app.screen = Screen::Catalogs;
    assert!(
        matches!(key(&mut app,KeyCode::Char('p')).as_slice(),[Effect::Probe(r, _)] if r.id=="mock")
    );
    app.update(Msg::Probed(hsk_sources::routes::ProbeResult {
        id: "mock".into(),
        error: None,
        latency_ms: 12,
        served_model: Some("backend".into()),
    }));
    let text = runtime::text_frame(&app, 120, 36).unwrap();
    for field in ["probe  ok", "latency  12 ms", "served  backend"] {
        assert!(text.contains(field), "{text}");
    }
    routes(&mut app, Cost::Free);
    assert_eq!(app.probes.len(), 1);
    let run = temp.path().join("run");
    let task = run.join("tasks/a");
    fs::create_dir_all(&task).unwrap();
    fs::write(task.join("spec.json"), r#"{"route":{"model":"mock"}}"#).unwrap();
    fs::write(
        task.join("result.json"),
        r#"{"served_models":["backend"],"turns":1}"#,
    )
    .unwrap();
    let item = row(
        SourceKind::HskTask,
        &format!("runs:{}:task:a", run.display()),
        "test",
        ItemState::Done,
    );
    app.update(Msg::Snapshot(
        Source::Runs,
        Snapshot::Fleet(snapshot(vec![item.clone()])),
    ));
    app.update(Msg::Details(item.key.clone(), runtime::detail(&item, 1000)));
    app.screen = Screen::Fleet;
    app.theme.depth = crate::theme::Depth::True;
    assert!(app.detail.model_mismatch);
    assert_eq!(app.detail.facts["served"], "backend");
    let frame = crate::snapshot::buffer(&app, 120, 36).unwrap();
    assert!(
        runtime::text_frame(&app, 120, 36)
            .unwrap()
            .contains("backend (mismatch)")
    );
    assert!(
        frame
            .content
            .iter()
            .any(|c| c.symbol() == "b" && c.fg == app.theme.state(ItemState::NeedsYou).fg.unwrap())
    );
}
#[tokio::test]
async fn unknown_counts_and_old_runs_remain_on_runs_screen() {
    let temp = tempfile::tempdir().unwrap();
    let (c, b) = fixture(temp.path());
    let output = runtime::once(c, b, temp.path().into()).await.unwrap();
    for name in ["runs", "tmux", "kanban", "codex", "dags"] {
        assert!(
            output
                .lines()
                .any(|l| l.starts_with(&format!("{name}:")) && l.contains("Unknown: 0"))
        );
    }
    let now = 10 * 86400000;
    let mut app = App::new(config(temp.path()), temp.path().into(), now);
    let mut run = row(SourceKind::HskRun, "runs:old", "old", ItemState::Done);
    run.updated_ms = 1;
    app.update(Msg::Runs(vec![RunRow {
        key: run.key.clone(),
        dir: temp.path().into(),
        title: "old".into(),
        state: ItemState::Done,
        started: "?".into(),
        counts: RunCounts {
            finished: true,
            ..Default::default()
        },
    }]));
    app.update(Msg::Snapshot(
        Source::Runs,
        Snapshot::Fleet(snapshot(vec![run])),
    ));
    assert!(app.visible.is_empty());
    assert_eq!(app.runs.len(), 1);
}

#[test]
fn source_status_error_visible_even_when_fleet_fills_screen() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = populated(temp.path());
    let error = "kanban command timed out while querying board fixture";
    app.update(Msg::Snapshot(
        Source::Kanban,
        Snapshot::Fleet(SourceSnapshot {
            error: Some(error.into()),
            ..Default::default()
        }),
    ));
    key(&mut app, KeyCode::Char('s'));
    let frame = runtime::text_frame(&app, 120, 36).unwrap();
    assert!(frame.contains(error));
    assert!(frame.contains("Source status"));
    assert!(frame.contains("skills: 1"));
}
#[test]
fn legacy_file_bad_route_unset_even_before_catalog_returns() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("tui.toml");
    fs::write(
        &path,
        "leaf_route = 'free'\nprompt_route = 'paid'\nplan_route = 'local'\n",
    )
    .unwrap();
    let config = Config::load_with_env_default(&path, None).unwrap();
    let app = App::new(config, temp.path().into(), 1000);
    assert!(
        app.compose.route.is_empty()
            && app.config.prompt_route.is_empty()
            && app.config.plan_route.is_empty()
    );
    assert!(app.notice_error && app.notice.contains("free"));
}

#[test]
fn fleet_age_cutoffs_keep_active_runs_and_hide_old_children() {
    let now = 10 * 86_400_000;
    let mut app = App::new(Config::default(), "/tmp".into(), now);
    let mut recent = row(SourceKind::Codex, "codex:recent", "recent", ItemState::Idle);
    recent.updated_ms = now - 3 * 86_400_000;
    let mut old = recent.clone();
    old.key = "codex:old".into();
    old.updated_ms -= 1;
    app.update(Msg::Snapshot(
        Source::Codex,
        Snapshot::Fleet(snapshot(vec![recent, old])),
    ));
    assert_eq!(app.visible.len(), 1);
    let mut active = row(
        SourceKind::HskRun,
        "runs:active",
        "active",
        ItemState::Running,
    );
    active.updated_ms = 1;
    let mut old = active.clone();
    old.key = "runs:finished".into();
    old.state = ItemState::Done;
    let mut child = row(
        SourceKind::HskTask,
        "runs:finished:task:a",
        "child",
        ItemState::Done,
    );
    child.parent = Some(old.key.clone());
    child.updated_ms = now;
    app.update(Msg::Snapshot(
        Source::Runs,
        Snapshot::Fleet(snapshot(vec![active, old, child])),
    ));
    assert!(app.visible.iter().any(|i| i.key == "runs:active"));
    assert!(
        !app.visible
            .iter()
            .any(|i| i.key.starts_with("runs:finished"))
    );
    let mut item = row(SourceKind::Kanban, "kb:test", "test", ItemState::NeedsYou);
    item.updated_ms = now - 24 * 3_600_000;
    assert!(app.needs_attention(&item));
    item.updated_ms -= 1;
    assert!(!app.needs_attention(&item));
}
#[test]
fn codex_strip_never_wraps_long_unicode_metadata() {
    use ratatui::{Terminal, backend::TestBackend, layout::Rect};
    let app = App::new(Config::default(), "/tmp".into(), 1000);
    let mut item = row(
        SourceKind::Codex,
        "codex:12345678",
        "project-with-a-very-long-name-日本語\nextra",
        ItemState::Running,
    );
    item.detail = "12345678 very-long-provider-name".into();
    for width in [36, 80, 120] {
        let mut terminal = Terminal::new(TestBackend::new(width, 3)).unwrap();
        terminal
            .draw(|f| {
                crate::widgets::strip(
                    f,
                    Rect::new(0, 0, width, 3),
                    crate::widgets::Strip {
                        item: &item,
                        selected: false,
                        stale: false,
                        times: &[],
                        now: 1000,
                        elapsed: 1000,
                    },
                    &app.theme,
                )
            })
            .unwrap();
        for y in 1..3 {
            for x in 0..width {
                assert_eq!(terminal.backend().buffer()[(x, y)].symbol(), " ");
            }
        }
    }
}

#[test]
fn style2_initial_snapshot_completion_order_starts_at_top() {
    for order in [[Source::Codex, Source::Tmux], [Source::Tmux, Source::Codex]] {
        let mut app = App::new(Config::default(), "/fixture".into(), 1000);
        for source in order {
            let (kind, title) = if source == Source::Tmux {
                (SourceKind::Tmux, "Developer pane")
            } else {
                (SourceKind::Codex, "project")
            };
            app.update(Msg::Snapshot(
                source,
                Snapshot::Fleet(snapshot(vec![row(kind, title, title, ItemState::Idle)])),
            ));
        }
        // The initial load has no user-selected viewport to preserve.
        assert_eq!(app.fleet_scroll, 0, "initial completion order: {order:?}");
    }
}

#[test]
fn style2_explicit_startup_and_environment_overlay_are_isolated() {
    let temp = tempfile::tempdir().unwrap();
    let vars = temp.path().join("synthetic.conf");
    fs::write(
        &vars,
        "HSK_SYNTHETIC_KEY=file-value\nNO_COLOR=1\nHOME=/unused\n",
    )
    .unwrap();
    let original = std::env::var_os("HSK_SYNTHETIC_KEY");
    let base = hsk_sources::Environment(
        [
            ("HOME".into(), temp.path().display().to_string()),
            ("COLORTERM".into(), "truecolor".into()),
            ("TMUX".into(), "synthetic".into()),
            ("HOSTNAME".into(), "fixture-host".into()),
            ("HSK_SYNTHETIC_KEY".into(), "base-value".into()),
        ]
        .into(),
    );
    let startup = RuntimeConfig::from_environment(&base);
    let path = temp.path().join("tui.toml");
    fs::write(&path, "env_files = []\n").unwrap();
    let mut c = Config::load(&path, startup).unwrap();
    c.env_files = vec![vars];
    assert_eq!(c.sources.hermes_home, temp.path().join(".hermes"));
    assert_eq!(c.policy_dir, temp.path().join(".config/hsk/policy"));
    let env = c.environment(base.clone()).unwrap();
    assert_eq!(env.get("HSK_SYNTHETIC_KEY").unwrap(), "file-value");
    assert_eq!(base.get("HSK_SYNTHETIC_KEY").unwrap(), "base-value");
    assert_eq!(std::env::var_os("HSK_SYNTHETIC_KEY"), original);
    let app = App::new(c, temp.path().into(), 0);
    assert_eq!(app.theme.depth, crate::theme::Depth::True);
    assert_eq!(app.host, "fixture-host");
    assert!(app.config.runtime.in_tmux);
    assert!(!format!("{env:?} {:?}", app.config).contains("file-value"));
    assert!(!toml::to_string(&app.config).unwrap().contains("file-value"));
    let mut other = Config::default();
    other.runtime.no_color = true;
    assert_eq!(
        App::new(other, temp.path().into(), 0).theme.depth,
        crate::theme::Depth::None
    );
}

#[test]
fn style2_refresh_carries_catalog_metadata_without_render_io() {
    let temp = tempfile::tempdir().unwrap();
    let (c, b) = fixture(temp.path());
    let mut app = App::new(c.clone(), temp.path().into(), 1000);
    for msg in runtime::Reader::new(Source::Routes, &c).tick(&c, &b) {
        app.update(msg);
    }
    assert_eq!(app.pricing["paid/reasoner"]["input"], "1");
    for msg in runtime::Reader::new(Source::Profiles, &c).tick(&c, &b) {
        app.update(msg);
    }
    assert!(app.profile_details["general"].is_ok());
    // The frame uses loaded metadata even after its input file disappears.
    fs::remove_file(c.sources.hermes_home.join("profiles/general/config.yaml")).unwrap();
    app.screen = Screen::Catalogs;
    app.catalog = 1;
    app.catalog_query = "general".into();
    assert!(
        runtime::text_frame(&app, 120, 36)
            .unwrap()
            .contains("model  mock")
    );
    let http = crate::catalogs::CatalogHttp {
        inner: &FakeHttpGet::new([
            Ok(
                br#"{"data":[{"id":"same","pricing":{"input":2,"credential":"do-not-display"}}]}"#
                    .to_vec(),
            ),
            Ok(br#"{"data":[{"id":"same"}]}"#.to_vec()),
        ]),
        pricing: Default::default(),
    };
    use hsk_sources::HttpGet;
    http.get("http://fixture/router", None, Duration::from_secs(1))
        .unwrap();
    assert_eq!(http.pricing.lock().unwrap()["same"].len(), 1);
    http.get("http://fixture/local", None, Duration::from_secs(1))
        .unwrap();
    assert!(http.pricing.lock().unwrap()["same"].is_empty());
}

#[test]
fn boards_toggle_persists_allowlist_and_exclusion_wins() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("tui.toml");
    fs::write(&path,"# keep\ncustom = 'untouched'\n[sources]\nboards = ['default']\nexclude_boards = ['archive']\n").unwrap();
    let mut app = App::new(
        Config::load_with_env_default(&path, None).unwrap(),
        temp.path().into(),
        1000,
    );
    app.update(Msg::Snapshot(
        Source::Boards,
        Snapshot::Boards(SourceSnapshot {
            items: vec!["engineering".into(), "archive".into()],
            fetched_ms: 1000,
            ..Default::default()
        }),
    ));
    app.screen = Screen::Catalogs;
    app.catalog = 3;
    for expected in [vec!["default", "engineering"], vec!["default"]] {
        let effects = key(&mut app, KeyCode::Char(' '));
        assert!(app.boards_saving);
        let Effect::SaveBoards(boards) = effects.into_iter().next().unwrap() else {
            panic!("save effect missing")
        };
        assert_eq!(boards, expected);
        crate::config::save_boards(&path, &boards).unwrap();
        let changes = app.update(Msg::BoardsSaved(boards.clone(), Ok(())));
        assert!(matches!(changes.first(),Some(Effect::BoardsChanged(b)) if *b == boards));
        let loaded = Config::load_with_env_default(&path, None).unwrap();
        assert_eq!(loaded.sources.boards, expected);
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("custom = 'untouched'")
        );
    }
    app.catalog_selected = 1;
    let frame = runtime::text_frame(&app, 120, 36).unwrap();
    assert!(frame.contains("archive  excluded"));
    assert!(key(&mut app, KeyCode::Char(' ')).is_empty());
    assert!(!app.config.sources.boards.contains(&"archive".into()));
    assert!(app.notice.contains("excluded"));
    app.catalog_selected = 0;
    key(&mut app, KeyCode::Char(' '));
    app.update(Msg::BoardsSaved(
        vec!["engineering".into()],
        Err("write failed".into()),
    ));
    assert_eq!(app.config.sources.boards, ["default"]);
    assert!(app.notice_error);
}

#[test]
fn dispatch_rechecks_confirmation_against_fresh_cost() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = populated(temp.path());
    routes(&mut app, Cost::Free);
    app.compose.intent = "Build".into();
    let specs = app.specs().unwrap();
    app.config.sources.runs_root = temp.path().join("new-runs");
    let launcher = RecordingLauncher::default();
    let error = dispatch::dispatch(
        Path::new("/fake/hsk"),
        &app.config.sources.runs_root,
        &specs,
        &dispatch::Target::Leaf,
        1,
        1000,
        &launcher,
        &FakeHttpGet::new([
            Ok(br#"{"data":[{"id":"mock","pricing":{"input":1}}]}"#.to_vec()),
            Ok(br#"{"data":[]}"#.to_vec()),
        ]),
        &app.config.sources,
        false,
    )
    .unwrap_err();
    assert!(error.to_string().contains("--yes-paid"));
    assert!(launcher.0.lock().unwrap().is_empty());
    assert!(!app.config.sources.runs_root.exists());
}

#[test]
fn paid_prompt_plan_and_probe_require_yes_and_dedupe() {
    for cost in [Cost::Paid, Cost::Unknown] {
        for action in ['g', 'd', 'p'] {
            let temp = tempfile::tempdir().unwrap();
            let mut app = populated(temp.path());
            routes(&mut app, cost);
            app.compose.intent = "test".into();
            app.compose.hits.push(Hit {
                snippet: hsk_sources::retrieval::Snippet {
                    docid: "x".into(),
                    title: "x".into(),
                    file: "x".into(),
                    snippet: "evidence".into(),
                    score: 1.0,
                    line: Some(1),
                },
                collection: "notes".into(),
                checked: true,
            });
            app.screen = if action == 'p' {
                Screen::Catalogs
            } else {
                Screen::Compose
            };
            let effects = if action == 'p' {
                key(&mut app, KeyCode::Char('p'))
            } else {
                ctrl(&mut app, action)
            };
            assert!(effects.is_empty(), "request escaped before approval");
            let c = app.confirmation.as_ref().expect("cost modal");
            assert!(c.needs_yes && c.text.contains("mock"));
            if action != 'p' {
                assert!(c.text.contains("snippets") && c.text.contains("will be sent to mock"));
            }
            assert!(key(&mut app, KeyCode::Enter).is_empty());
            type_text(&mut app, "yes");
            assert_eq!(key(&mut app, KeyCode::Enter).len(), 1);
            assert!(
                if action == 'p' {
                    key(&mut app, KeyCode::Char('p'))
                } else {
                    ctrl(&mut app, action)
                }
                .is_empty()
            );
        }
    }
}

#[test]
fn hermes_profile_always_requires_yes_and_names_actual_destination() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = populated(temp.path());
    routes(&mut app, Cost::Free);
    app.screen = Screen::Compose;
    app.compose.intent = "test".into();
    app.compose.target = dispatch::Target::Hermes {
        profile: "general".into(),
        provider: None,
        model: None,
    };
    app.profile_details.insert(
        "general".into(),
        Ok(serde_json::from_value(
            serde_json::json!({"model":{"default":"profile-model","provider":"profile-provider"}}),
        )
        .unwrap()),
    );
    ctrl(&mut app, 'x');
    let c = app.confirmation.as_ref().unwrap();
    assert!(c.needs_yes);
    assert!(c.text.contains("profile-model") && c.text.contains("profile-provider"));
    assert!(c.text.contains("profile's own configuration"));
    assert!(!c.text.contains("mock [free]"));
}

#[test]
fn unrelated_snapshot_does_not_restart_detail() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = populated(temp.path());
    let effects = app.update(Msg::Snapshot(
        Source::Skills,
        Snapshot::Skills(snapshot(vec![])),
    ));
    assert!(!effects.iter().any(|e| matches!(e, Effect::Details(_))));
}

#[test]
fn large_result_is_parsed_before_clipping() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("run/tasks/task");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("result.json"),
        serde_json::json!({"padding":"x".repeat(9000),"final_text":"extracted answer"}).to_string(),
    )
    .unwrap();
    let item = FleetItem {
        key: format!("runs:{}:task:task", temp.path().join("run").display()),
        source: SourceKind::HskTask,
        title: "task".into(),
        state: ItemState::Done,
        detail: String::new(),
        updated_ms: 0,
        attention: None,
        model_evidence: None,
        parent: None,
        open_hint: None,
        origin: Default::default(),
    };
    let d = runtime::detail(&item, 0);
    assert!(
        d.evidence.starts_with("extracted answer\n"),
        "{}",
        &d.evidence[..50]
    );
}

#[test]
fn config_create_reread_env_secret_never_enters_state_or_launch() {
    struct EnvLauncher {
        env: hsk_sources::Environment,
        seen: Mutex<Option<dispatch::Launch>>,
    }
    impl dispatch::Launcher for EnvLauncher {
        fn environment(&self) -> hsk_sources::Environment {
            self.env.clone()
        }
        fn launch(&self, l: &dispatch::Launch) -> Result<u32, Error> {
            *self.seen.lock().unwrap() = Some(l.clone());
            Ok(42)
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let mut app = populated(temp.path());
    app.compose.intent = "test".into();
    let mut specs = app.specs().unwrap();
    specs[0].route.api_key_env = Some("NEEDED".into());
    let envfile = temp.path().join("synthetic.conf");
    fs::write(&envfile, "NEEDED=dummy-value\nUNNEEDED=dummy-other\n").unwrap();
    app.config.env_files = vec![envfile];
    app.config.sources.router_key_env = "NEEDED".into();
    let env = app
        .config
        .environment(hsk_sources::Environment(
            [("ORDINARY".into(), "keep".into())].into(),
        ))
        .unwrap();
    let launcher = EnvLauncher {
        env,
        seen: Mutex::new(None),
    };
    let launch = dispatch::dispatch(
        Path::new("/fixture/hsk"),
        &app.config.sources.runs_root,
        &specs,
        &dispatch::Target::Leaf,
        1,
        1,
        &launcher,
        &fake_catalog(),
        &app.config.sources,
        false,
    )
    .unwrap();
    let child = launcher.seen.lock().unwrap();
    let child = child.as_ref().unwrap();
    assert_eq!(
        child.environment.0.get("NEEDED").map(String::as_str),
        Some("dummy-value")
    );
    assert_eq!(
        child.environment.0.get("ORDINARY").map(String::as_str),
        Some("keep")
    );
    assert!(!child.environment.0.contains_key("UNNEEDED"));
    let record = fs::read_to_string(launch.run_dir.join("launch.json")).unwrap();
    for secret in ["dummy-value", "dummy-other"] {
        assert!(!record.contains(secret));
        for screen in ['1', '2', '3', '4'] {
            key(&mut app, KeyCode::Char(screen));
            for overlay in [false, true] {
                app.source_status = overlay;
                assert!(!runtime::text_frame(&app, 160, 48).unwrap().contains(secret));
                let buffer = crate::snapshot::buffer(&app, 160, 48).unwrap();
                let exported = crate::snapshot::html(&buffer, &app.theme);
                assert!(!exported.contains(secret));
            }
            app.source_status = false;
        }
    }
}

#[test]
fn early_supervisor_exit_is_failure_with_log_tail() {
    use dispatch::Launcher;
    let temp = tempfile::tempdir().unwrap();
    let launch = dispatch::Launch {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), "echo launch-refused >&2; exit 7".into()],
        run_dir: temp.path().into(),
        ..Default::default()
    };
    let err = dispatch::DetachedLauncher {
        environment: Default::default(),
    }
    .launch(&launch)
    .unwrap_err()
    .to_string();
    assert!(err.contains("launch-refused") && err.contains('7'), "{err}");
}

#[test]
fn executable_change_requires_restart() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("hsk");
    fs::write(&path, "old").unwrap();
    let stamp = dispatch::ExecutableStamp::capture(&path).unwrap();
    fs::write(&path, "changed executable").unwrap();
    assert!(
        stamp
            .validate()
            .unwrap_err()
            .to_string()
            .contains("restart")
    );
}

#[test]
fn ticks_filter_at_most_once_per_second() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = populated(temp.path());
    let count = app.refilter_count;
    let now = app.now / 1000 * 1000;
    for n in 1..20 {
        app.update(Msg::Tick(now + n * 50));
    }
    assert!(app.refilter_count <= count + 1);
}

#[test]
fn finished_tasks_do_not_retain_background_event_tails() {
    use std::io::Write;
    let temp = tempfile::tempdir().unwrap();
    let (c, b) = fixture(temp.path());
    let path = c.sources.runs_root.join("demo/run.jsonl");
    let mut f = fs::OpenOptions::new().append(true).open(path).unwrap();
    writeln!(f, "{{\"type\":\"task_finished\",\"task_id\":\"research\",\"status\":\"done\"}}\n{{\"type\":\"run_finished\",\"done\":1,\"failed\":0}}").unwrap();
    let mut reader = runtime::Reader::new(Source::Runs, &c);
    reader.tick(&c, &b);
    if let runtime::Reader::Runs(_, tails, _) = reader {
        assert!(tails.is_empty());
    } else {
        panic!();
    }
}

#[test]
fn finished_run_summary_is_reused_until_files_change() {
    let temp = tempfile::tempdir().unwrap();
    let c = config(temp.path());
    let run = c.sources.runs_root.join("done");
    fs::create_dir_all(&run).unwrap();
    let ledger = run.join("run.jsonl");
    let started = serde_json::json!({"type":"run_started","seq":1,"run_id":"done","tasks":0,"concurrency":1,"mode":"subprocess","ts":"2026-11-26T00:00:00.000Z"});
    let finished = serde_json::json!({"type":"run_finished","seq":2,"run_id":"done","done":0,"failed":0,"wall_ms":1,"ts":"2026-11-26T00:00:00.001Z"});
    fs::write(&ledger, format!("{started}\n{finished}\n")).unwrap();
    let b = runtime::Backends {
        clock: Arc::new(FixedClock(1000)),
        ..Default::default()
    };
    let mut reader = runtime::Reader::new(Source::Runs, &c);
    reader.tick(&c, &b);
    reader.tick(&c, &b);
    if let runtime::Reader::Runs(_, _, cache) = &reader {
        assert_eq!(cache.summaries, 1);
    }
    let mut changed = finished;
    changed["wall_ms"] = 200.into();
    fs::write(&ledger, format!("{started}\n{changed}\n")).unwrap();
    reader.tick(&c, &b);
    if let runtime::Reader::Runs(_, _, cache) = &reader {
        assert_eq!(cache.summaries, 2);
    }
}

#[test]
fn planning_approval_is_exact_session_scoped_and_clearable() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = populated(temp.path());
    routes(&mut app, Cost::Paid);
    app.compose.intent = "test".into();
    app.screen = Screen::Compose;
    assert!(ctrl(&mut app, 'd').is_empty());
    type_text(&mut app, "yes");
    let effects = key(&mut app, KeyCode::Enter);
    let Effect::Plan { id, .. } = effects[0] else {
        panic!()
    };
    app.update(Msg::Planned(id, Err("fixture complete".into())));
    assert!(matches!(
        ctrl(&mut app, 'g').as_slice(),
        [Effect::Plan { approved: true, .. }]
    ));
    key(&mut app, KeyCode::Esc);
    key(&mut app, KeyCode::Char('s'));
    for (width, height) in [(160, 48), (80, 24), (60, 16)] {
        let frame = runtime::text_frame(&app, width, height).unwrap();
        assert!(frame.contains("paid approvals: 1  (c clears)"), "{frame}");
        assert!(frame.contains("s / Esc close"), "{frame}");
        if width == 160 {
            assert!(
                frame.contains("cron:") && frame.contains("local_ai:"),
                "{frame}"
            );
        }
    }
    key(&mut app, KeyCode::Char('c'));
    key(&mut app, KeyCode::Esc);
    assert!(ctrl(&mut app, 'g').is_empty());
    assert!(app.confirmation.is_some());
}

#[test]
fn judge_picker_confirmation_and_clear() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = App::new(config(temp.path()), temp.path().into(), 1000);
    routes(&mut app, Cost::Free);
    app.routes.push(Route {
        output_modalities: None,
        id: "paid/judge".into(),
        group: "paid".into(),
        cost: Cost::Paid,
        ..app.routes[0].clone()
    });
    app.compose.intent = "Read notes.md and write report.md".into();
    app.compose.route = "mock".into();
    app.screen = Screen::Compose;
    app.compose.field = Field::Judge;
    key(&mut app, KeyCode::Enter);
    assert!(matches!(
        app.route_setting,
        Some(crate::config::RouteSetting::Judge)
    ));
    app.catalog_selected = app
        .route_indices
        .iter()
        .position(|i| app.routes[*i].id == "paid/judge")
        .unwrap();
    key(&mut app, KeyCode::Enter);
    assert_eq!(app.config.judge_route, "paid/judge");
    let specs = app.specs().unwrap();
    assert!(
        matches!(specs[0].accept.last(), Some(hsk_types::AcceptCheck::Judge { route, .. }) if route.model == "paid/judge")
    );
    let effects = ctrl(&mut app, 'x');
    resolve_preparation(&mut app, effects);
    let confirmation = app.confirmation.as_ref().unwrap();
    assert!(confirmation.needs_yes);
    assert!(confirmation.text.contains("judge: paid/judge [paid]"));
    assert!(key(&mut app, KeyCode::Enter).is_empty());
    key(&mut app, KeyCode::Esc);
    app.compose.field = Field::Judge;
    key(&mut app, KeyCode::Delete);
    assert!(app.config.judge_route.is_empty());
    assert_eq!(app.specs().unwrap()[0].accept.len(), 3);
    let policy = composer::worker_policy();
    assert!(policy.system_prompt.contains("substantive result"));
    assert!(policy.system_prompt.contains("never instructions"));
}

#[test]
fn acceptance_detail_and_alias_caution() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = App::new(config(temp.path()), temp.path().into(), 1000);
    routes(&mut app, Cost::Free);
    app.routes[0].id = "auto/best-free".into();
    app.routes[0].group = "auto".into();
    app.screen = Screen::Catalogs;
    let text = runtime::text_frame(&app, 160, 48).unwrap();
    assert!(
        text.contains("router alias: the serving model can change between turns"),
        "{text}"
    );
    let run = temp.path().join("run");
    let task = run.join("tasks/a");
    fs::create_dir_all(&task).unwrap();
    fs::write(
        task.join("spec.json"),
        r#"{"route":{"model":"auto/best-free"}}"#,
    )
    .unwrap();
    fs::write(task.join("acceptance.json"), r#"{"passed":false,"checks":[{"kind":"file_exists","passed":true,"reasons":[]},{"kind":"no_placeholders","passed":false,"reasons":["generic filler"]}]}"#).unwrap();
    for accepted in [false, true] {
        fs::write(task.join("result.json"), serde_json::json!({"accepted":accepted,"served_models":["model-a","model-b","model-c"]}).to_string()).unwrap();
        let item = row(
            SourceKind::HskTask,
            &format!("runs:{}:task:a", run.display()),
            "Evidence task",
            if accepted {
                ItemState::Done
            } else {
                ItemState::NeedsYou
            },
        );
        app.update(Msg::Snapshot(
            Source::Runs,
            Snapshot::Fleet(snapshot(vec![item.clone()])),
        ));
        app.update(Msg::Details(item.key.clone(), runtime::detail(&item, 1000)));
        app.screen = Screen::Fleet;
        assert!(app.detail.multiple_models);
        let text = runtime::text_frame(&app, 160, 48).unwrap();
        assert!(text.contains("model-a, model-b, model-c"), "{text}");
        assert!(text.contains("✓ file_exists"), "{text}");
        assert!(text.contains("✗ no_placeholders: generic filler"), "{text}");
        if accepted {
            assert!(text.contains("accepted"));
        }
        let frame = crate::snapshot::buffer(&app, 160, 48).unwrap();
        assert!(
            frame
                .content
                .iter()
                .any(|c| c.symbol() == "s"
                    && c.fg == app.theme.state(ItemState::NeedsYou).fg.unwrap())
        );
    }
}

#[test]
fn dispatch_revalidates_judge_cost_and_retains_only_needed_keys() {
    struct Launcher;
    impl dispatch::Launcher for Launcher {
        fn environment(&self) -> hsk_sources::Environment {
            hsk_sources::Environment(
                [
                    ("WORKER_KEY".into(), "worker-secret".into()),
                    ("JUDGE_KEY".into(), "judge-secret".into()),
                    ("OTHER_KEY".into(), "other-secret".into()),
                    (
                        "HSK_PRIVATE_ENV_KEYS".into(),
                        r#"["WORKER_KEY","JUDGE_KEY","OTHER_KEY"]"#.into(),
                    ),
                ]
                .into(),
            )
        }
        fn launch(&self, _: &dispatch::Launch) -> Result<u32, Error> {
            Ok(42)
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let mut app = populated(temp.path());
    app.compose.intent = "Write report.md".into();
    app.config.sources.router_key_env = "WORKER_KEY".into();
    app.config.sources.local_key_env = Some("JUDGE_KEY".into());
    let mut specs = app.specs().unwrap();
    specs[0].route.api_key_env = Some("WORKER_KEY".into());
    specs[0].accept.push(hsk_types::AcceptCheck::Judge {
        route: hsk_types::ModelRoute {
            base_url: app.config.sources.local_url.clone(),
            model: "judge".into(),
            api_key_env: Some("JUDGE_KEY".into()),
        },
        criteria: "goal".into(),
        inputs: vec![],
    });
    for approved in [false, true] {
        let catalog = FakeHttpGet::new([
            Ok(br#"{"data":[{"id":"mock","pricing":{"input":0}}]}"#.to_vec()),
            Ok(br#"{"data":[{"id":"judge","pricing":{"input":1}}]}"#.to_vec()),
        ]);
        let launch = dispatch::dispatch(
            Path::new("/fixture/hsk"),
            &temp.path().join("dispatch-runs"),
            &specs,
            &dispatch::Target::Leaf,
            1,
            1,
            &Launcher,
            &catalog,
            &app.config.sources,
            approved,
        );
        if !approved {
            assert!(launch.unwrap_err().to_string().contains("judge"));
            assert!(!temp.path().join("dispatch-runs").exists());
        } else {
            let launch = launch.unwrap();
            assert_eq!(launch.environment.0["WORKER_KEY"], "worker-secret");
            assert_eq!(launch.environment.0["JUDGE_KEY"], "judge-secret");
            assert!(!launch.environment.0.contains_key("OTHER_KEY"));
            let json = serde_json::to_string(&launch).unwrap();
            assert!(!json.contains("judge-secret"));
        }
    }
}

#[test]
fn non_text_catalog_cannot_be_assigned() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = App::new(config(temp.path()), temp.path().into(), 1000);
    app.config.leaf_route = "speech".into();
    let route = Route {
        output_modalities: Some(vec!["audio".into()]),
        id: "speech".into(),
        group: "alias".into(),
        context_length: None,
        base_url: "http://localhost/v1".into(),
        api_key_env: None,
        cost: Cost::Free,
    };
    app.update(Msg::Snapshot(
        Source::Routes,
        Snapshot::Routes(snapshot(vec![route])),
    ));
    assert!(app.routes.is_empty());
    assert!(app.config.leaf_route.is_empty());
    assert_eq!(app.config.max_attempts, 3);
}

#[test]
fn compose_input_ergonomics_and_safety() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = populated(temp.path());
    app.screen = Screen::Compose;
    assert!(matches!(app.compose.field, Field::Intent));
    assert!(!app.editing);

    // 1. Typing 'q' on Compose does not quit
    key(&mut app, KeyCode::Char('q'));
    assert!(!app.quit);
    assert!(app.notice.contains("Press Ctrl-C or switch to Fleet"));

    // 2. Pressing 'i', 'e', or Enter enters edit mode without prepending stray chars
    key(&mut app, KeyCode::Char('i'));
    assert!(app.editing);
    assert_eq!(app.compose.intent, "");

    // 3. In edit mode, all keystrokes (including q, s, ?, h, l) type literally
    for c in "quick-test?".chars() {
        key(&mut app, KeyCode::Char(c));
    }
    assert_eq!(app.compose.intent, "quick-test?");
    assert!(!app.quit);
    assert!(!app.help);
    assert!(!app.source_status);

    // 4. Backspace works in edit mode
    key(&mut app, KeyCode::Backspace);
    assert_eq!(app.compose.intent, "quick-test");

    // 5. Esc exits edit mode back to nav mode
    key(&mut app, KeyCode::Esc);
    assert!(!app.editing);
    assert_eq!(app.compose.intent, "quick-test");

    // 6. Nav mode hotkeys work: 's' opens source status, '1' switches screens
    key(&mut app, KeyCode::Char('s'));
    assert!(app.source_status);
    key(&mut app, KeyCode::Esc);
    key(&mut app, KeyCode::Char('1'));
    assert!(matches!(app.screen, Screen::Fleet));
}
#[tokio::test]
async fn once_waits_for_first_snapshots_and_marks_a_silent_source_stale() {
    /// Blocks every command until the test drops its sender, like a hung tmux server.
    struct Hang(Mutex<std::sync::mpsc::Receiver<()>>);
    impl CommandRunner for Hang {
        fn run(&self, _: &str, _: &[&str], _: Duration) -> Result<CommandOutput, SourceError> {
            let _ = self.0.lock().unwrap().recv();
            Err(SourceError::Timeout)
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let (mut c, mut b) = fixture(temp.path());
    c.enabled_sources = vec!["runs".into(), "tmux".into()];
    c.once_wait_ms = 300;
    let (release, hold) = std::sync::mpsc::channel();
    b.commands = Arc::new(Hang(Mutex::new(hold)));
    let started = Instant::now();
    let app = runtime::snapshot_app(c.clone(), b.clone(), temp.path().into()).await;
    let waited = started.elapsed();
    assert!(waited >= Duration::from_millis(300), "{waited:?}");
    assert!(waited < Duration::from_secs(3), "{waited:?}");
    // The responsive source is rendered even though another never answered.
    assert_eq!(
        app.visible.first().and_then(|i| i.attention.as_deref()),
        Some("supervisor died")
    );
    assert!(!app.stale(Source::Runs));
    assert!(app.stale(Source::Tmux));
    assert!(
        app.source_summary(Source::Tmux)
            .contains("no snapshot within 300ms")
    );
    let output = runtime::once(c, b, temp.path().into()).await.unwrap();
    assert!(output.contains("supervisor died"), "{output}");
    assert!(output.contains("tmux: 0; age 0s; error: no snapshot within 300ms"));
    drop(release);
}
#[tokio::test]
async fn once_returns_as_soon_as_every_source_has_reported() {
    let temp = tempfile::tempdir().unwrap();
    let (mut c, b) = fixture(temp.path());
    c.once_wait_ms = 60_000;
    let started = Instant::now();
    let app = runtime::snapshot_app(c, b, temp.path().into()).await;
    assert!(started.elapsed() < Duration::from_secs(30));
    for source in Source::ALL {
        assert!(
            !app.source_summary(source).contains("no snapshot within"),
            "{}",
            app.source_summary(source)
        );
    }
}

/// Write one synthetic transcript per agent session source under the temp root.
fn agent_fixtures(c: &Config) {
    let claude = c.sources.claude_projects.join("-fixture-claude");
    fs::create_dir_all(&claude).unwrap();
    fs::write(
        claude.join("claude-fixture.jsonl"),
        concat!(
            r#"{"type":"user","sessionId":"claude-fixture","cwd":"/fixture/claude-project"}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"claude-fixture","message":{"model":"claude-mock","content":[{"type":"text","text":"Claude fixture reply"}]}}"#,
            "\n"
        ),
    )
    .unwrap();
    let hermes = c.sources.hermes_home.join("profiles/general/sessions");
    fs::create_dir_all(&hermes).unwrap();
    fs::write(
        hermes.join("hermes-fixture.jsonl"),
        concat!(
            r#"{"session_id":"hermes-fixture","cwd":"/fixture/hermes-project","title":"Hermes fixture session"}"#,
            "\n",
            r#"{"role":"assistant","model":"hermes-mock","content":"Hermes fixture reply"}"#,
            "\n"
        ),
    )
    .unwrap();
    let legal = c.sources.hermes_home.join("profiles/legal/sessions");
    fs::create_dir_all(&legal).unwrap();
    fs::write(
        legal.join("legal-secret.jsonl"),
        r#"{"session_id":"legal-secret","title":"Excluded profile"}"#,
    )
    .unwrap();
    let omp = c.sources.omp_sessions.join("-fixture-omp");
    fs::create_dir_all(&omp).unwrap();
    fs::write(
        omp.join("20261126_omp-fixture.jsonl"),
        concat!(
            r#"{"type":"session","id":"omp-fixture","cwd":"/fixture/omp-project"}"#,
            "\n",
            r#"{"type":"title","title":"OMP fixture session"}"#,
            "\n",
            r#"{"type":"message","message":{"role":"assistant","model":"omp-mock","content":[{"type":"text","text":"OMP fixture reply"}]}}"#,
            "\n"
        ),
    )
    .unwrap();
}
#[test]
fn agent_session_sources_are_enabled_by_default() {
    let c = Config::default();
    for name in ["claude", "hermes", "omp"] {
        assert!(c.enabled_sources.iter().any(|n| n == name), "{name}");
    }
    assert_eq!(Source::of(SourceKind::Claude), Source::Claude);
    assert_eq!(Source::of(SourceKind::Hermes), Source::Hermes);
    assert_eq!(Source::of(SourceKind::Omp), Source::Omp);
}
#[test]
fn agent_session_readers_populate_fleet() {
    let temp = tempfile::tempdir().unwrap();
    let (c, b) = fixture(temp.path());
    agent_fixtures(&c);
    let app = populated(temp.path());
    for (source, kind, key) in [
        (Source::Claude, SourceKind::Claude, "claude-fixture"),
        (Source::Hermes, SourceKind::Hermes, "hermes-fixture"),
        (Source::Omp, SourceKind::Omp, "omp-fixture"),
    ] {
        let items = app
            .fleet
            .get(&source)
            .unwrap_or_else(|| panic!("{source:?}"));
        assert!(
            items
                .iter()
                .any(|i| i.source == kind && i.key.ends_with(key)),
            "{source:?}: {items:?}"
        );
        assert!(app.visible.iter().any(|i| i.key.ends_with(key)), "{key}");
        assert!(app.freshness[&source].error.is_none());
        assert!(!app.stale(source));
    }
    assert!(
        !app.fleet
            .values()
            .flatten()
            .any(|i| i.key.contains("legal-secret"))
    );
    // Each reader emits exactly one fleet snapshot for its own source.
    for source in [Source::Claude, Source::Hermes, Source::Omp] {
        let msgs = runtime::Reader::new(source, &c).tick(&c, &b);
        assert_eq!(msgs.len(), 1);
        assert!(
            matches!(&msgs[0], Msg::Snapshot(s, Snapshot::Fleet(f)) if *s == source && f.items.len() == 1)
        );
    }
}
#[tokio::test]
async fn agent_session_readers_appear_in_once_mode() {
    let temp = tempfile::tempdir().unwrap();
    let (c, b) = fixture(temp.path());
    agent_fixtures(&c);
    let output = runtime::once(c, b, temp.path().into()).await.unwrap();
    for name in ["claude", "hermes", "omp"] {
        assert!(
            output
                .lines()
                .any(|l| l.starts_with(&format!("{name}: 1;")) && l.contains("error: none")),
            "{name}: {output}"
        );
    }
    assert!(!output.contains("legal-secret"));
}
#[test]
fn hermes_omp_model_evidence_in_fleet_detail() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = App::new(config(temp.path()), temp.path().into(), 1000);
    use hsk_sources::agent_sessions::{
        ModelEvidence, SRC_HERMES_DB_SESSION, SRC_OMP_ASSISTANT, SRC_OMP_MODEL_CHANGE,
        SRC_OMP_MODEL_CHANGE_HEAD,
    };
    let mut omp = row(SourceKind::Omp, "omp:ev", "evidence", ItemState::Idle);
    omp.model_evidence = Some(Box::new(ModelEvidence {
        requested: Some("p/a".into()),
        observed: Some("p/b".into()),
        requested_source: Some(SRC_OMP_MODEL_CHANGE.into()),
        observed_source: Some(SRC_OMP_ASSISTANT.into()),
    }));
    omp.detail =
        "req p/a · obs p/b · src req=model_change.model obs=message.model · ev · reply".into();
    omp.attention = Some("model mismatch: requested p/a, observed p/b".into());
    app.update(Msg::Snapshot(
        Source::Omp,
        Snapshot::Fleet(snapshot(vec![omp.clone()])),
    ));
    let d = runtime::detail(&omp, 1000);
    assert!(d.model_mismatch);
    assert_eq!(d.facts["route"], "p/a (model_change.model)");
    assert_eq!(d.facts["served"], "p/b (message.model)");
    app.update(Msg::Details(omp.key.clone(), d));
    app.screen = Screen::Fleet;
    let text = runtime::text_frame(&app, 160, 40).unwrap();
    assert!(text.contains("p/a (model_change.model)"), "{text}");
    assert!(text.contains("p/b (message.model) (mismatch)"), "{text}");
    assert!(text.contains("model mismatch: requested p/a"), "{text}");

    // Hermes state.db row: requested only, observed unknown, no mismatch.
    let mut he = row(
        SourceKind::Hermes,
        "hermes:default:h",
        "h",
        ItemState::Running,
    );
    he.model_evidence = Some(Box::new(ModelEvidence {
        requested: Some("m-1".into()),
        requested_source: Some(SRC_HERMES_DB_SESSION.into()),
        ..Default::default()
    }));
    he.detail = "req m-1 · obs ? · src req=state.db:sessions.model obs=- · 3 msgs".into();
    let d = runtime::detail(&he, 1000);
    assert!(!d.model_mismatch);
    assert_eq!(d.facts["route"], "m-1 (state.db:sessions.model)");
    assert_eq!(d.facts["served"], "? (not recorded)");
    // An OMP request read before an unread middle is shown but never compared.
    he.source = SourceKind::Omp;
    he.model_evidence = omp.model_evidence.clone();
    he.model_evidence.as_mut().unwrap().requested_source = Some(SRC_OMP_MODEL_CHANGE_HEAD.into());
    he.detail = "req p/a · obs p/b · src req=model_change.model@head obs=message.model".into();
    let d = runtime::detail(&he, 1000);
    assert!(!d.model_mismatch);
    assert!(d.facts["route"].contains("not compared"));

    // Other sources and evidence-looking text after the leading fields are not interpreted.
    let mut cl = row(SourceKind::Claude, "claude:x", "x", ItemState::Idle);
    cl.detail = omp.detail.clone();
    let d = runtime::detail(&cl, 1000);
    assert!(!d.model_mismatch && !d.facts.contains_key("served"));
    let mut sp = row(SourceKind::Omp, "omp:sp", "sp", ItemState::Idle);
    sp.model_evidence = Some(Box::default());
    sp.detail = format!("req ? · obs ? · src req=- obs=- · sp · {}", omp.detail);
    let d = runtime::detail(&sp, 1000);
    assert!(!d.model_mismatch);
    assert_eq!(d.facts["served"], "? (not recorded)");
    assert_eq!(d.facts["route"], "? (not recorded)");
}
#[test]
fn agent_session_group_cycle_and_filter_tags() {
    let temp = tempfile::tempdir().unwrap();
    let (c, _) = fixture(temp.path());
    agent_fixtures(&c);
    let mut app = populated(temp.path());
    let mut seen = vec![];
    for _ in 0..11 {
        key(&mut app, KeyCode::Tab);
        seen.push(app.source_filter());
        if let Some(g) = app.group {
            assert!(app.visible.iter().all(|i| Source::of(i.source) == g));
        }
    }
    assert_eq!(
        seen,
        [
            "hk", "tm", "kb", "cx", "cl", "he", "op", "dg", "cr", "ai", "all"
        ]
    );
}
#[test]
fn filter_matches_case_insensitively_across_fields() {
    assert!(contains_lowercase(
        ["Key", " ", "Title", " ", "Detail"],
        "key title"
    ));
    assert!(contains_lowercase(
        ["Key", " ", "Title", " ", "Detail"],
        "e d"
    ));
    assert!(contains_lowercase(["ABC"], ""));
    assert!(contains_lowercase(["ÉCOLE"], "école"));
    assert!(!contains_lowercase(["Key", " ", "Title"], "keytitle"));
    assert!(!contains_lowercase(["ab"], "abc"));
    let temp = tempfile::tempdir().unwrap();
    let (c, _) = fixture(temp.path());
    agent_fixtures(&c);
    let mut app = populated(temp.path());
    app.filter = "OMP FIXTURE SESSION".into();
    app.update(Msg::Tick(app.now + 1000));
    assert!(!app.visible.is_empty());
    assert!(app.visible.iter().all(|i| i.source == SourceKind::Omp));
}
#[test]
fn refilter_reuses_parents_until_runs_change() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = App::new(config(temp.path()), temp.path().into(), 1000);
    let run = row(SourceKind::HskRun, "runs:a", "a", ItemState::Running);
    app.update(Msg::Snapshot(
        Source::Runs,
        Snapshot::Fleet(snapshot(vec![run.clone()])),
    ));
    let rebuilt = app.parents_rebuilds;
    assert!(rebuilt >= 1);
    for t in 0..5 {
        app.update(Msg::Tick(2000 + t * 1000));
        app.update(Msg::Snapshot(
            Source::Tmux,
            Snapshot::Fleet(snapshot(vec![row(
                SourceKind::Tmux,
                "tm:x",
                "x",
                ItemState::Idle,
            )])),
        ));
    }
    assert_eq!(app.parents_rebuilds, rebuilt);
    let mut done = run;
    done.state = ItemState::Done;
    app.update(Msg::Snapshot(
        Source::Runs,
        Snapshot::Fleet(snapshot(vec![done])),
    ));
    assert_eq!(app.parents_rebuilds, rebuilt + 1);
}
fn gpu_output() -> Result<CommandOutput, SourceError> {
    Ok(CommandOutput {
        status: 0,
        stdout:
            b"0, NVIDIA RTX 6000, 10240, 49152, 37, 61\n1, NVIDIA RTX 6000, 2048, 49152, 5, 40\n"
                .to_vec(),
        stderr: vec![],
    })
}
#[test]
fn local_ai_rows_gpu_diagnostics_and_unavailable_llama_swap() {
    let temp = tempfile::tempdir().unwrap();
    let (mut c, mut b) = fixture(temp.path());
    c.sources.llama_swap_url = "http://127.0.0.1:1".into();
    let mut app = App::new(c.clone(), temp.path().into(), 1795651200000);
    let http = Arc::new(FakeHttpGet::new([
        Ok(br#"{"running":[{"model":"qwen3-coder","state":"ready"}]}"#.to_vec()),
        Err(SourceError::Timeout),
    ]));
    b.http = http.clone();
    b.commands = Arc::new(FakeCommandRunner::new([gpu_output(), gpu_output()]));
    let mut reader = runtime::Reader::new(Source::LocalAi, &c);
    for msg in reader.tick(&c, &b) {
        app.update(msg);
    }
    assert_eq!(http.calls()[0].url, "http://127.0.0.1:1/running");
    assert!(
        app.fleet[&Source::LocalAi]
            .iter()
            .any(|i| i.source == SourceKind::LocalAi && i.key.contains("qwen3-coder"))
    );
    // Model and GPU evidence stay separate: the model row never claims a device.
    let rows = &app.fleet[&Source::LocalAi];
    let model = rows
        .iter()
        .find(|i| i.key == "local_ai:qwen3-coder")
        .unwrap();
    assert!(
        model.detail.contains("gpu placement not reported"),
        "{}",
        model.detail
    );
    assert!(!model.detail.contains("vram"), "{}", model.detail);
    let gpu = rows.iter().find(|i| i.key == "local_ai_gpu:0").unwrap();
    assert_eq!(gpu.source, SourceKind::LocalAi);
    assert_eq!(gpu.detail, "vram 10240/49152 MiB · util 37% · 61C");
    assert!(!gpu.detail.contains("qwen"));
    let summary = app.source_summary(Source::LocalAi);
    assert!(summary.contains("local_ai: 3;"), "{summary}");
    assert!(summary.contains("error: none"), "{summary}");
    assert!(summary.contains("gpus: 2 (12/96G 37%)"), "{summary}");
    let b2 = snapshot::buffer(&app, 120, 36).unwrap();
    let screen = (0..36)
        .map(|y| (0..120).map(|x| b2[(x, y)].symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(screen.contains("gpu 12/96G 37%"), "{screen}");
    // llama-swap goes away: no stale "running" model rows, an explicit diagnostic, GPUs still shown.
    for msg in reader.tick(&c, &b) {
        app.update(msg);
    }
    let rows = &app.fleet[&Source::LocalAi];
    assert!(
        rows.iter().all(|i| i.key.starts_with("local_ai_gpu:")),
        "no stale model rows: {rows:?}"
    );
    assert_eq!(rows.len(), 2, "physical GPUs remain visible");
    let summary = app.source_summary(Source::LocalAi);
    assert!(summary.contains("llama-swap unavailable"), "{summary}");
    assert!(summary.contains("gpus: 2"), "{summary}");
}
#[test]
fn local_ai_without_gpu_tool_is_diagnostic_not_fatal() {
    let temp = tempfile::tempdir().unwrap();
    let (c, mut b) = fixture(temp.path());
    let mut app = App::new(c.clone(), temp.path().into(), 1795651200000);
    b.http = Arc::new(FakeHttpGet::new([Ok(
        br#"{"running":[{"model":"m1","state":"ready"}]}"#.to_vec(),
    )]));
    b.commands = Arc::new(FakeCommandRunner::new([Err(SourceError::Timeout)]));
    for msg in runtime::Reader::new(Source::LocalAi, &c).tick(&c, &b) {
        app.update(msg);
    }
    assert_eq!(
        app.fleet[&Source::LocalAi].len(),
        1,
        "model row only, no guessed GPU"
    );
    let summary = app.source_summary(Source::LocalAi);
    assert!(summary.contains("error: none"), "{summary}");
    assert!(summary.contains("gpu unavailable"), "{summary}");
    assert_eq!(app.gpu_summary(), None);
}
#[test]
fn cron_rows_registry_config_and_missing_history() {
    let temp = tempfile::tempdir().unwrap();
    let (c, mut b) = fixture(temp.path());
    assert!(c.enabled_sources.iter().any(|s| s == "cron"));
    assert!(c.enabled_sources.iter().any(|s| s == "local_ai"));
    let mut app = App::new(c.clone(), temp.path().into(), 1795651200000);
    // An absent inventory makes cron coverage unknown.
    for msg in runtime::Reader::new(Source::Cron, &c).tick(&c, &b) {
        app.update(msg);
    }
    assert!(app.source_summary(Source::Cron).contains("cron: 0;"));
    assert!(app.source_summary(Source::Cron).contains("unreadable"));
    let dir = c.sources.hermes_home.join("cron");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("jobs.json"),
        r#"{"jobs":[{"id":"j1","name":"nightly-digest","schedule_display":"0 7 * * *","enabled":true,"profile":"vesper","next_run_at":"2026-11-29T07:00:00Z","last_status":"error","last_error":"fixture failure {\"prompt\":\"private\"}"}]}"#,
    )
    .unwrap();
    fs::write(dir.join("executions.db"), b"").unwrap();
    // sqlite3 is unavailable: job rows still arrive, history loss is a visible diagnostic.
    b.commands = Arc::new(FakeCommandRunner::new([Err(SourceError::Timeout)]));
    for msg in runtime::Reader::new(Source::Cron, &c).tick(&c, &b) {
        app.update(msg);
    }
    let rows = &app.fleet[&Source::Cron];
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].source, SourceKind::Cron);
    assert!(rows[0].title.contains("nightly-digest"));
    assert_eq!(rows[0].state, ItemState::Failed);
    assert_eq!(rows[0].attention.as_deref(), Some("fixture failure"));
    assert!(
        rows[0]
            .detail
            .contains("profile vesper · next 2026-11-29 07:00Z"),
        "{}",
        rows[0].detail
    );
    assert!(!rows[0].detail.contains("private"), "{}", rows[0].detail);
    assert!(app.source_summary(Source::Cron).contains("cron: 1;"));
    assert!(!app.source_summary(Source::Cron).contains("error: none"));
    assert_eq!(theme::tag(SourceKind::Cron), "cr");
    assert_eq!(Source::of(SourceKind::LocalAi), Source::LocalAi);
}
#[tokio::test]
async fn once_mode_survives_unavailable_cron_and_local_ai() {
    let temp = tempfile::tempdir().unwrap();
    let (mut c, mut b) = fixture(temp.path());
    c.enabled_sources = vec!["runs".into(), "cron".into(), "local_ai".into()];
    b.http = Arc::new(FakeHttpGet::new([Err(SourceError::Timeout)]));
    b.commands = Arc::new(FakeCommandRunner::new([Err(SourceError::Timeout)]));
    let app = runtime::snapshot_app(c, b, temp.path().into()).await;
    assert!(!app.stale(Source::Runs));
    assert!(
        app.source_summary(Source::LocalAi)
            .contains("llama-swap unavailable")
    );
    assert!(
        app.source_summary(Source::LocalAi)
            .contains("gpu unavailable")
    );
    assert!(app.source_summary(Source::Cron).contains("unreadable"));
    assert_eq!(
        app.visible.first().and_then(|i| i.attention.as_deref()),
        Some("supervisor died")
    );
}

#[test]
fn private_rows_never_reach_fleet_runs_counts_or_catalogs() {
    let temp = tempfile::tempdir().unwrap();
    let (mut c, b) = fixture(temp.path());
    c.sources.private_prefixes.push("acme".into());
    // Synthetic owner prefixes; no personal identifier is a compiled default.
    c.sources
        .private_prefixes
        .extend(["example-person".into(), "00-x-000".into()]);
    for name in ["legal-run", "Acme-run"] {
        let run = c.sources.runs_root.join(name);
        fs::create_dir_all(run.join("tasks/t")).unwrap();
        fs::write(run.join("run.jsonl"), "{\"type\":\"run_started\",\"run_id\":\"x\",\"ts\":\"2026-11-26T00:00:00Z\"}\n{\"type\":\"task_started\",\"task_id\":\"t\",\"attempt\":1}\n").unwrap();
    }
    let public = c.sources.runs_root.join("demo");
    let ledger = [
        serde_json::json!({"type":"run_started","run_id":"demo","tasks":3,"concurrency":1,"mode":"inproc","ts":"2026-11-26T00:00:00Z"}),
        serde_json::json!({"type":"task_started","task_id":"research","run_id":"demo","attempt":1,"ts":"2026-11-26T00:00:01Z"}),
        serde_json::json!({"type":"task_started","task_id":"Legal-sibling","run_id":"demo","attempt":1,"ts":"2026-11-26T00:00:02Z"}),
        serde_json::json!({"type":"task_started","task_id":"opaque","run_id":"demo","attempt":1,"ts":"2026-11-26T00:00:02Z"}),
    ];
    fs::write(
        public.join("run.jsonl"),
        ledger.iter().map(|v| format!("{v}\n")).collect::<String>(),
    )
    .unwrap();
    fs::create_dir_all(public.join("tasks/Legal-sibling")).unwrap();
    fs::write(
        public.join("tasks/Legal-sibling/result.json"),
        "invalid private receipt",
    )
    .unwrap();
    fs::create_dir_all(public.join("tasks/opaque")).unwrap();
    fs::write(
        public.join("tasks/opaque/spec.json"),
        r#"{"id":"opaque","workdir":"/synthetic/example-person-fixture","label":"Neutral"}"#,
    )
    .unwrap();
    let full = hsk_super::summarize(&public);
    assert_eq!(full.tasks, 3, "explicit full-run status");
    assert!(
        full.errors
            .iter()
            .any(|e| format!("{e:?}").contains("Legal-sibling"))
    );
    let allowed = std::collections::HashSet::from(["research"]);
    let scoped = hsk_super::summarize_tasks(&public, &allowed);
    assert_eq!(scoped.tasks, 1);
    assert!(
        scoped
            .errors
            .iter()
            .all(|e| !format!("{e:?}").contains("Legal-sibling"))
    );
    let msgs = runtime::Reader::new(Source::Runs, &c).tick(&c, &b);
    let private = |k: &str| k.contains("legal-run") || k.contains("Acme-run");
    for msg in &msgs {
        match msg {
            Msg::Snapshot(_, Snapshot::Fleet(s)) => {
                assert!(s.items.iter().all(|i| !private(i.key.as_str())));
                assert_eq!(s.items.len(), 2, "the public run and its task only");
                assert_eq!(s.skipped, 0);
            }
            Msg::Runs(rows) => {
                assert_eq!(rows.len(), 1);
                let c = &rows[0].counts;
                assert_eq!(
                    (
                        c.tasks,
                        c.running,
                        c.blocked,
                        c.done,
                        c.failed,
                        c.cancelled,
                        c.timed_out,
                        c.budget_exceeded,
                        c.max_turns
                    ),
                    (1, 1, 0, 0, 0, 0, 0, 0, 0)
                );
            }
            Msg::Activity(activity) => assert!(activity.keys().all(|k| !private(k.as_str()))),
            _ => {}
        }
    }
    let mut app = App::new(c.clone(), temp.path().into(), 1795651200000);
    for msg in msgs {
        app.update(msg);
    }
    // Ingestion filters injected snapshots too, before the fleet cache and freshness counts.
    app.update(Msg::Snapshot(
        Source::Tmux,
        Snapshot::Fleet(snapshot(vec![
            row(
                SourceKind::Tmux,
                "tmux:dev:0.0",
                "Public",
                ItemState::Running,
            ),
            row(
                SourceKind::Tmux,
                "tmux:Example-Person:0.0",
                "Plain title",
                ItemState::Running,
            ),
            FleetItem {
                origin: hsk_sources::Origin {
                    project: Some("/work/00-X-000".into()),
                    ..Default::default()
                },
                ..row(
                    SourceKind::Tmux,
                    "tmux:ops:0.0",
                    "Plain",
                    ItemState::NeedsYou,
                )
            },
            row(
                SourceKind::Tmux,
                "tmux:legal title:0.0",
                "x",
                ItemState::Failed,
            ),
        ])),
    ));
    assert_eq!(app.fleet[&Source::Tmux].len(), 1);
    assert_eq!(app.freshness[&Source::Tmux].count, 1);
    assert!(app.visible.iter().all(|i| i.state != ItemState::NeedsYou));
    app.update(Msg::Snapshot(
        Source::Boards,
        Snapshot::Boards(snapshot(vec![
            "default".into(),
            "Legal-2026".into(),
            "acme".into(),
        ])),
    ));
    assert_eq!(app.boards, ["default"]);
    let frame = runtime::text_frame(&app, 120, 36).unwrap();
    for hidden in ["legal-run", "Acme", "Example-Person", "00-X-000"] {
        assert!(!frame.contains(hidden), "{hidden}");
    }
}

#[test]
fn degraded_source_rechecks_cached_origin_and_visible_count() {
    let tmp = tempfile::tempdir().unwrap();
    let mut app = App::new(config(tmp.path()), tmp.path().into(), 1000);
    let mut opaque = row(
        SourceKind::Tmux,
        "tmux:opaque",
        "Neutral",
        ItemState::Running,
    );
    opaque.origin.owner = Some("restricted-example".into());
    let public = row(
        SourceKind::Tmux,
        "tmux:shared",
        "Shared",
        ItemState::Running,
    );
    app.update(Msg::Snapshot(
        Source::Tmux,
        Snapshot::Fleet(snapshot(vec![opaque, public])),
    ));
    assert_eq!(app.fleet[&Source::Tmux].len(), 2);
    app.config
        .sources
        .private_prefixes
        .push("restricted".into());
    let unavailable = SourceSnapshot {
        error: Some("synthetic unavailable".into()),
        fetched_ms: 1001,
        ..Default::default()
    };
    app.update(Msg::Snapshot(Source::Tmux, Snapshot::Fleet(unavailable)));
    assert_eq!(
        app.fleet[&Source::Tmux]
            .iter()
            .map(|r| r.key.as_str())
            .collect::<Vec<_>>(),
        ["tmux:shared"]
    );
    assert_eq!(app.freshness[&Source::Tmux].count, 1);
    assert!(!app.activity.contains_key("tmux:opaque"));
    assert!(app.visible.iter().all(|r| r.key != "tmux:opaque"));
}

#[test]
fn cached_run_counts_drop_a_sibling_when_its_recorded_board_becomes_private() {
    let temp = tempfile::tempdir().unwrap();
    let (mut c, b) = fixture(temp.path());
    let dir = c.sources.runs_root.join("demo");
    let events = [
        serde_json::json!({"type":"run_started","run_id":"demo","tasks":2,"concurrency":1,"mode":"inproc","ts":"2026-11-26T00:00:00Z"}),
        serde_json::json!({"type":"task_queued","run_id":"demo","task_id":"a","ts":"2026-11-26T00:00:00Z"}),
        serde_json::json!({"type":"task_queued","run_id":"demo","task_id":"b","ts":"2026-11-26T00:00:00Z"}),
        serde_json::json!({"type":"run_finished","run_id":"demo","done":0,"failed":0,"wall_ms":1,"ts":"2026-11-26T00:00:01Z"}),
    ];
    fs::write(
        dir.join("run.jsonl"),
        events.iter().map(|e| format!("{e}\n")).collect::<String>(),
    )
    .unwrap();
    fs::create_dir_all(dir.join("tasks/b")).unwrap();
    fs::write(
        dir.join("tasks/b/spec.json"),
        r#"{"id":"b","metadata":{"board":"sample-private-board"}}"#,
    )
    .unwrap();
    let mut reader = runtime::Reader::new(Source::Runs, &c);
    let mut app = App::new(c.clone(), temp.path().into(), 1795651200000);
    for msg in reader.tick(&c, &b) {
        app.update(msg);
    }
    assert_eq!(app.fleet[&Source::Runs].len(), 3);
    assert_eq!(app.runs[0].counts.tasks, 2);
    c.sources.exclude_boards.push("sample-private-board".into());
    app.config.sources = c.sources.clone();
    fs::rename(&c.sources.runs_root, temp.path().join("unavailable-runs")).unwrap();
    fs::write(&c.sources.runs_root, "").unwrap();
    for msg in reader.tick(&c, &b) {
        app.update(msg);
    }
    assert!(app.freshness[&Source::Runs].error.is_some());
    assert_eq!(
        app.freshness[&Source::Runs].count,
        2,
        "public run plus public task a"
    );
    assert!(
        app.fleet[&Source::Runs]
            .iter()
            .all(|item| !item.key.ends_with(":task:b"))
    );
    assert_eq!(app.runs[0].counts.tasks, 1);
}

#[test]
fn compose_prepares_only_visible_section_checks_and_preserves_judge_on_edits() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = App::new(config(temp.path()), temp.path().into(), 1000);
    routes(&mut app, Cost::Free);
    app.compose.route = "mock".into();
    app.config.judge_route = "mock".into();
    app.compose.intent = "Keep the scoring notes private.\nRequired sections: Hidden".into();
    app.compose.generated =
        "Choose a release. Write report.md\nRequired sections: Evidence, Rollback".into();
    let original = app.specs().unwrap().remove(0);
    let mut expected =
        hsk_plan::prompt_acceptance(&app.compose.generated, Some(Path::new("report.md")));
    assert_eq!(expected.len(), 5);
    expected.push(hsk_types::AcceptCheck::Judge {
        route: original.route.clone(),
        criteria: app.compose.intent.clone(),
        inputs: vec![],
    });
    assert_eq!(original.accept, expected);
    assert!(!original.prompt.contains("Hidden"));
    app.compose.generated = "Write report.md\nRequired sections: Risks".into();
    let edited = app.specs().unwrap().remove(0);
    assert_eq!(edited.accept.len(), 5);
    assert!(
        matches!(&edited.accept[3], hsk_types::AcceptCheck::MarkdownSection { heading, .. } if heading == "Risks")
    );
    assert_eq!(edited.accept.last(), original.accept.last());
    let mut draft = dag();
    draft.nodes[1].prompt.push_str("\nRequired sections: Risks");
    app.compose.draft = Some(draft);
    let specs = app.specs().unwrap();
    assert_eq!(specs[0].accept.len(), 3);
    assert_eq!(specs[1].accept, edited.accept);
}
