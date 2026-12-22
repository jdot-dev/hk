use hsk_sources::{FakeHttpGet, SourceError, SourcesConfig, routes::*};
use serde_json::json;
fn list(ids: &[&str]) -> Result<Vec<u8>, SourceError> {
    Ok(
        json!({"data":ids.iter().map(|id|json!({"id":id})).collect::<Vec<_>>()} )
            .to_string()
            .into_bytes(),
    )
}
#[test]
fn catalog_merges_local_with_route_endpoints_and_rejects_symbols() {
    let c = SourcesConfig {
        router_url: "http://router/v1".into(),
        router_key_env: "ROUTER_KEY".into(),
        local_url: "http://local/v1".into(),
        local_key_env: Some("LOCAL_KEY".into()),
        ..Default::default()
    };
    let http = FakeHttpGet::new([
        list(&["vendor/one", "free", "paid", "local"]),
        list(&["local-model"]),
    ]);
    let catalog = fetch_catalog(&http, &c, 1).unwrap();
    assert_eq!(catalog.len(), 2);
    let local = catalog.iter().find(|r| r.id == "local-model").unwrap();
    assert_eq!(local.cost, Cost::Local);
    assert_eq!(local.group, "llama-swap");
    assert_eq!(local.model_route().base_url, c.local_url);
    assert_eq!(
        local.model_route().api_key_env.as_deref(),
        Some("LOCAL_KEY")
    );
    assert_eq!(
        catalog[0].model_route().api_key_env.as_deref(),
        Some("ROUTER_KEY")
    );
}
#[test]
fn fresh_catalog_refuses_missing_id_and_fetch_failure() {
    let c = SourcesConfig::default();
    let route = hsk_types::ModelRoute {
        model: "missing/exact-id".into(),
        base_url: c.router_url.clone(),
        api_key_env: Some(c.router_key_env.clone()),
    };
    let http = FakeHttpGet::new([list(&["vendor/other"]), list(&[])]);
    assert!(
        validate_fresh(&http, &c, std::slice::from_ref(&route), 1)
            .unwrap_err()
            .to_string()
            .contains("missing/exact-id")
    );
    let http = FakeHttpGet::new([Err(SourceError::Timeout)]);
    assert!(
        validate_fresh(&http, &c, &[route], 1)
            .unwrap_err()
            .to_string()
            .contains("timed out")
    );
}

#[tokio::test]
async fn probe_success_error_and_one_attempt() {
    for fail in [false, true] {
        let mock = hsk_mock::MockServer::start(hsk_mock::MockConfig {
            faults: hsk_mock::FaultConfig {
                server_error_probability: if fail { 1.0 } else { 0.0 },
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let route = Route {
            output_modalities: None,
            id: "mock".into(),
            group: "alias".into(),
            base_url: mock.base_url().into(),
            api_key_env: None,
            context_length: None,
            cost: Cost::Unknown,
        };
        let result = probe(&route, &hsk_sources::Environment::default(), true).await;
        assert_eq!(result.error.is_some(), fail);
        if !fail {
            assert_eq!(result.served_model.as_deref(), Some("mock"));
        }
        assert_eq!(mock.stats().requests_total, 1);
    }
}

#[test]
fn validate_fresh_returns_pricing_even_when_id_is_unchanged() {
    let cfg = hsk_sources::SourcesConfig {
        router_url: "http://fixture/v1".into(),
        router_key_env: String::new(),
        ..Default::default()
    };
    let http = hsk_sources::FakeHttpGet::new([
        Ok(br#"{"data":[{"id":"model:free","pricing":{"input":0.1}}]}"#.to_vec()),
        Ok(br#"{"data":[]}"#.to_vec()),
    ]);
    let costs = hsk_sources::routes::validate_fresh(
        &http,
        &cfg,
        &[hsk_types::ModelRoute {
            base_url: cfg.router_url.clone(),
            model: "model:free".into(),
            api_key_env: None,
        }],
        0,
    )
    .unwrap();
    assert_eq!(costs, [hsk_sources::routes::Cost::Paid]);
}

#[test]
fn chain_gate_covers_every_entry_and_lists_the_chain_in_order() {
    use hsk_sources::routes::{Cost, Gate, RequestAction, request_chain_gate, request_gate};
    let chain = [
        ("lab/primary", Cost::Free),
        ("lab/second", Cost::Paid),
        ("lab/third", Cost::Unknown),
    ];
    // A paid fallback behind a free primary needs confirmation.
    let Gate::Confirm(text) = request_chain_gate(RequestAction::Plan, &chain, &|_| false, false)
    else {
        panic!("a paid fallback must require confirmation");
    };
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(lines[1], "1. primary \"lab/primary\" [free]");
    assert_eq!(lines[2], "2. fallback \"lab/second\" [paid]");
    assert_eq!(lines[3], "3. fallback \"lab/third\" [unknown]");
    assert!(lines[4].contains("\"lab/second\" [paid], \"lab/third\" [unknown]"));
    assert!(lines[4].contains("requires typed yes (--yes-paid)"));
    // An approval for the primary, or for one fallback, does not cover another entry.
    for approved in ["lab/primary", "lab/second"] {
        assert!(matches!(
            request_chain_gate(RequestAction::Plan, &chain, &|id| id == approved, false),
            Gate::Confirm(_)
        ));
    }
    assert_eq!(
        request_chain_gate(
            RequestAction::Plan,
            &chain,
            &|id| id != "lab/primary",
            false
        ),
        Gate::Proceed
    );
    assert_eq!(
        request_chain_gate(RequestAction::Plan, &chain, &|_| true, true),
        Gate::Ignore
    );
    // Free and local chains proceed; a one-entry chain is the ordinary gate.
    let free = [("lab/primary", Cost::Free), ("lab/local", Cost::Local)];
    assert_eq!(
        request_chain_gate(RequestAction::Prompt, &free, &|_| false, false),
        Gate::Proceed
    );
    assert_eq!(
        request_chain_gate(RequestAction::Prompt, &chain[1..2], &|_| false, false),
        request_gate(
            RequestAction::Prompt,
            "lab/second",
            Cost::Paid,
            false,
            false
        )
    );
}
