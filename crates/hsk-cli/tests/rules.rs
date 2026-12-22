//! Headless route rules and the privacy warning, against the mock only: planning fallbacks are
//! exact catalog entries, pass the cost gate, are named when they serve, and a configuration
//! without owner prefixes is reported at start.
use hsk_mock::{MockConfig, MockHandle, MockServer};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Output,
    time::Duration,
};
use tokio::process::Command;

const WARNING: &str = "hsk: warning: no personal private prefixes configured";

fn hsk(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hsk"));
    command
        .env("HOME", home)
        .env_remove("HSK_PLAN_FALLBACK_ROUTES")
        .env_remove("HSK_LLM_TIMEOUT_SECS");
    command
}
async fn output(command: &mut Command) -> Output {
    command.kill_on_drop(true);
    tokio::time::timeout(Duration::from_secs(90), command.output())
        .await
        .unwrap()
        .unwrap()
}
fn stderr(result: &Output) -> String {
    String::from_utf8_lossy(&result.stderr).into_owned()
}
/// A router with a free primary that always fails, a paid route and a free spare.
async fn router() -> (MockHandle, MockHandle) {
    let config: MockConfig = serde_json::from_value(json!({
        "models": [
            {"id": "free-a", "pricing": {"input": 0}},
            {"id": "paid-b", "pricing": {"input": 1}},
            {"id": "free-c", "pricing": {"input": 0}}
        ],
        "default_answer": "## Goal\nA generated task\n\n## Output file\nreport.md",
        "route_status": {"free-a": [503]}
    }))
    .unwrap();
    let empty: MockConfig = serde_json::from_value(json!({"models": []})).unwrap();
    (
        MockServer::start(config).await.unwrap(),
        MockServer::start(empty).await.unwrap(),
    )
}
fn config(root: &Path, router: &str, local: &str, extra: &str, sources: &str) -> PathBuf {
    let path = root.join("tui.toml");
    fs::write(
        &path,
        format!(
            "env_files = []\npolicy_dir = {:?}\n{extra}\n[sources]\nrouter_url = {router:?}\nlocal_url = {local:?}\nrouter_key_env = ''\nruns_root = {:?}\nskill_dirs = []\n{sources}\n",
            root.join("policy"),
            root.join("runs")
        ),
    )
    .unwrap();
    path
}
fn prompt(home: &Path, config: &Path, extra: &[&str]) -> Command {
    let mut command = hsk(home);
    command
        .args(["plan", "prompt", "--intent", "Build", "--route", "free-a"])
        .args(extra)
        .arg("--workdir")
        .arg(home)
        .arg("--config")
        .arg(config);
    command
}

#[tokio::test]
async fn fallback_id_missing_from_the_catalog_is_refused_by_name_before_any_request() {
    let temp = tempfile::tempdir().unwrap();
    let (mock, empty) = router().await;
    let path = config(temp.path(), mock.base_url(), empty.base_url(), "", "");
    let refused = output(&mut prompt(
        temp.path(),
        &path,
        &[
            "--fallback-route",
            "free-c",
            "--fallback-route",
            "gone/exact",
        ],
    ))
    .await;
    assert!(!refused.status.success());
    let text = stderr(&refused);
    assert!(
        text.contains("fallback route \"gone/exact\" is missing from the live catalog"),
        "{text}"
    );
    assert_eq!(mock.stats().requests_total, 0);
    // No catalog means no request either.
    let offline = config(temp.path(), "http://127.0.0.1:9", empty.base_url(), "", "");
    let refused = output(&mut prompt(
        temp.path(),
        &offline,
        &["--fallback-route", "free-c"],
    ))
    .await;
    assert!(!refused.status.success());
    assert_eq!(mock.stats().requests_total, 0);
}

#[tokio::test]
async fn paid_fallback_behind_a_free_primary_needs_yes_paid_and_is_named_when_it_serves() {
    let temp = tempfile::tempdir().unwrap();
    let (mock, empty) = router().await;
    let path = config(temp.path(), mock.base_url(), empty.base_url(), "", "");
    let chain = ["--fallback-route", "paid-b", "--fallback-route", "free-c"];
    let refused = output(&mut prompt(temp.path(), &path, &chain)).await;
    assert!(!refused.status.success());
    let text = stderr(&refused);
    let first = text.find("1. primary \"free-a\" [free]").expect(&text);
    let second = text.find("2. fallback \"paid-b\" [paid]").expect(&text);
    let third = text.find("3. fallback \"free-c\" [free]").expect(&text);
    assert!(first < second && second < third, "{text}");
    assert!(
        text.contains("\"paid-b\" [paid] requires typed yes (--yes-paid)"),
        "{text}"
    );
    assert_eq!(mock.stats().requests_total, 0);

    let mut approved = prompt(temp.path(), &path, &chain);
    let served = output(approved.arg("--yes-paid")).await;
    let text = stderr(&served);
    assert!(served.status.success(), "{text}");
    assert_eq!(
        String::from_utf8_lossy(&served.stdout).trim(),
        "## Goal\nA generated task\n\n## Output file\nreport.md"
    );
    assert!(
        text.contains(
            "Route: requested free-a; chain free-a -> paid-b -> free-c; served by paid-b"
        ),
        "{text}"
    );
    assert!(
        text.lines().any(|line| line == "served by fallback paid-b"),
        "{text}"
    );
    let by_model = mock.stats().by_model;
    assert!(by_model.get("free-a").is_some_and(|&n| n >= 1));
    assert_eq!(by_model.get("paid-b"), Some(&1));
    assert_eq!(by_model.get("free-c"), None);
}

#[tokio::test]
async fn configured_and_environment_chains_pass_the_same_checks() {
    let temp = tempfile::tempdir().unwrap();
    let (mock, empty) = router().await;
    // The documented setting.
    let listed = config(
        temp.path(),
        mock.base_url(),
        empty.base_url(),
        "plan_fallback_routes = ['paid-b']",
        "",
    );
    let refused = output(&mut prompt(temp.path(), &listed, &[])).await;
    assert!(!refused.status.success());
    let text = stderr(&refused);
    assert!(text.contains("2. fallback \"paid-b\" [paid]"), "{text}");
    assert!(text.contains("--yes-paid"), "{text}");
    // The deprecated variable: same catalog check and same cost gate.
    let plain = config(temp.path(), mock.base_url(), empty.base_url(), "", "");
    for (value, expected) in [
        ("paid-b", "2. fallback \"paid-b\" [paid]"),
        (
            "gone/exact",
            "fallback route \"gone/exact\" is missing from the live catalog",
        ),
    ] {
        let mut command = prompt(temp.path(), &plain, &[]);
        let refused = output(command.env("HSK_PLAN_FALLBACK_ROUTES", value)).await;
        assert!(!refused.status.success());
        let text = stderr(&refused);
        assert!(text.contains(expected), "{text}");
    }
    assert_eq!(mock.stats().requests_total, 0);
    // A free environment fallback serves and is named.
    let mut command = prompt(temp.path(), &plain, &[]);
    let served = output(command.env("HSK_PLAN_FALLBACK_ROUTES", "free-c")).await;
    let text = stderr(&served);
    assert!(served.status.success(), "{text}");
    assert!(text.contains("served by fallback free-c"), "{text}");
}

#[tokio::test]
async fn start_warns_when_no_personal_private_prefixes_are_configured() {
    let temp = tempfile::tempdir().unwrap();
    let (mock, empty) = router().await;
    let bare = config(temp.path(), mock.base_url(), empty.base_url(), "", "");
    let listing = output(hsk(temp.path()).args(["routes", "--config"]).arg(&bare)).await;
    assert!(listing.status.success());
    assert!(
        stderr(&listing).lines().any(|l| l == WARNING),
        "{}",
        stderr(&listing)
    );
    let planned = output(&mut prompt(
        temp.path(),
        &bare,
        &["--fallback-route", "free-c"],
    ))
    .await;
    assert!(stderr(&planned).lines().any(|l| l == WARNING));
    let owned = config(
        temp.path(),
        mock.base_url(),
        empty.base_url(),
        "",
        "private_prefixes = ['example-person', '00-x-000']",
    );
    let listing = output(hsk(temp.path()).args(["routes", "--config"]).arg(&owned)).await;
    assert!(listing.status.success());
    assert!(!stderr(&listing).contains("no personal private prefixes"));
}
