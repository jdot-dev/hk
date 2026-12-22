//! Route failover: the primary model route fails after its retry budget, fallback routes are tried in order.
use hsk_llm::*;
use hsk_mock::{MockConfig, MockServer};
use std::{collections::BTreeMap, time::Duration};

fn request(model: &str) -> ChatRequest {
    ChatRequest {
        model: model.into(),
        messages: vec![Message::User {
            content: "hello world".into(),
        }],
        tools: vec![],
        temperature: None,
        max_tokens: None,
    }
}
fn config(fallbacks: &[&str]) -> ClientConfig {
    ClientConfig {
        timeout: Duration::from_secs(10),
        retry: RetryPolicy {
            max_attempts: 2,
            base_ms: 1,
            max_ms: 2,
            ..Default::default()
        },
        fallback_routes: fallbacks.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    }
}
async fn server(routes: &[(&str, &[u16])]) -> hsk_mock::MockHandle {
    MockServer::start(MockConfig {
        route_status: routes
            .iter()
            .map(|(m, s)| (m.to_string(), s.to_vec()))
            .collect(),
        ..Default::default()
    })
    .await
    .unwrap()
}
fn counts(pairs: &[(&str, u64)]) -> BTreeMap<String, u64> {
    pairs.iter().map(|(m, n)| (m.to_string(), *n)).collect()
}

#[tokio::test]
async fn primary_success_attempts_no_fallback() {
    let server = server(&[]).await;
    let client = ChatClient::new(server.base_url(), None, config(&["backup"])).unwrap();
    assert_eq!(client.fallback_routes(), ["backup".to_string()]);
    let response = client.chat(&request("primary")).await.unwrap();
    assert!(!response.used_fallback());
    assert_eq!(response.fallback_route, None);
    assert!(response.failovers.is_empty());
    assert_eq!(server.stats().by_model, counts(&[("primary", 1)]));
    // The serialized form stays unchanged when no fallback was used.
    let wire = serde_json::to_value(&response).unwrap();
    assert!(wire.get("fallback_route").is_none() && wire.get("failovers").is_none());
}

#[tokio::test]
async fn primary_429_fails_over_after_retry_budget() {
    let server = server(&[("primary", &[429])]).await;
    let client = ChatClient::new(server.base_url(), None, config(&["backup"])).unwrap();
    let response = client.chat(&request("primary")).await.unwrap();
    assert!(response.used_fallback());
    assert_eq!(response.fallback_route.as_deref(), Some("backup"));
    assert_eq!(response.failovers.len(), 1);
    assert_eq!(response.failovers[0].route, "primary");
    assert!(response.failovers[0].error.contains("rate limited"));
    assert_eq!(
        response.message,
        Message::Assistant {
            content: Some("mock final answer".into()),
            tool_calls: vec![]
        }
    );
    // Two attempts on the primary (its whole retry budget), then one on the fallback.
    let stats = server.stats();
    assert_eq!(stats.by_model, counts(&[("primary", 2), ("backup", 1)]));
    assert_eq!(stats.by_status.get(&429), Some(&2));
    assert_eq!(stats.by_status.get(&200), Some(&1));
}

#[tokio::test]
async fn primary_5xx_fails_over_to_second_fallback() {
    for status in [500u16, 502, 503, 504] {
        let server = server(&[("primary", &[status]), ("backup-1", &[status])]).await;
        let client =
            ChatClient::new(server.base_url(), None, config(&["backup-1", "backup-2"])).unwrap();
        let response = client
            .chat_with_timeout(&request("primary"), Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(response.fallback_route.as_deref(), Some("backup-2"));
        let failed: Vec<_> = response
            .failovers
            .iter()
            .map(|f| f.route.as_str())
            .collect();
        assert_eq!(failed, ["primary", "backup-1"], "status {status}");
        assert_eq!(
            server.stats().by_model,
            counts(&[("primary", 2), ("backup-1", 2), ("backup-2", 1)])
        );
    }
}

#[tokio::test]
async fn primary_recovering_within_retry_budget_does_not_fail_over() {
    let server = server(&[("primary", &[503, 200])]).await;
    let client = ChatClient::new(server.base_url(), None, config(&["backup"])).unwrap();
    let response = client.chat(&request("primary")).await.unwrap();
    assert!(!response.used_fallback());
    assert_eq!(server.stats().by_model, counts(&[("primary", 2)]));
}

#[tokio::test]
async fn all_routes_fail_returns_routes_exhausted_in_order() {
    let server = server(&[("primary", &[503]), ("b1", &[429]), ("b2", &[500])]).await;
    let client = ChatClient::new(server.base_url(), None, config(&["b1", "b2"])).unwrap();
    let error = client.chat(&request("primary")).await.unwrap_err();
    let LlmError::RoutesExhausted { failures } = &error else {
        panic!("expected RoutesExhausted, got {error:?}");
    };
    let routes: Vec<_> = failures.iter().map(|f| f.route.as_str()).collect();
    assert_eq!(routes, ["primary", "b1", "b2"]);
    assert!(matches!(failures[0].error, LlmError::RateLimited { .. }));
    assert!(matches!(failures[1].error, LlmError::RateLimited { .. }));
    assert!(matches!(
        failures[2].error,
        LlmError::Http { status: 500, .. }
    ));
    assert!(matches!(
        error.last_error(),
        LlmError::Http { status: 500, .. }
    ));
    assert!(error.is_retryable(), "last route error is retryable");
    assert!(!error.is_fallback_eligible());
    let text = error.to_string();
    assert!(text.starts_with("all routes failed: primary: "), "{text}");
    assert!(text.contains("b2: HTTP 500"), "{text}");
    assert_eq!(
        server.stats().by_model,
        counts(&[("primary", 2), ("b1", 2), ("b2", 2)])
    );
}

#[tokio::test]
async fn rate_limit_on_last_route_exposes_retry_after() {
    let server = MockServer::start(MockConfig {
        route_status: [("primary".to_string(), vec![500]), ("b1".into(), vec![429])].into(),
        faults: hsk_mock::FaultConfig {
            retry_after_secs: 120,
            ..Default::default()
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let client = ChatClient::new(server.base_url(), None, config(&["b1"])).unwrap();
    let error = client.chat(&request("primary")).await.unwrap_err();
    // Retry-After above max_retry_after_ms returns at once, and still fails over.
    assert!(matches!(error, LlmError::RoutesExhausted { .. }));
    assert_eq!(error.retry_after_ms(), Some(120_000));
    assert_eq!(
        server.stats().by_model,
        counts(&[("primary", 2), ("b1", 1)])
    );
}

#[tokio::test]
async fn transport_failure_on_every_route_is_exhausted() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    drop(listener);
    let client = ChatClient::new(&url, None, config(&["b1"])).unwrap();
    let error = client.chat(&request("primary")).await.unwrap_err();
    let LlmError::RoutesExhausted { failures } = &error else {
        panic!("expected RoutesExhausted, got {error:?}");
    };
    assert_eq!(failures.len(), 2);
    assert!(
        failures
            .iter()
            .all(|f| matches!(f.error, LlmError::Connect(_)))
    );
}

#[tokio::test]
async fn non_eligible_primary_error_skips_fallback() {
    let server = server(&[("primary", &[400])]).await;
    let client = ChatClient::new(server.base_url(), None, config(&["backup"])).unwrap();
    let error = client.chat(&request("primary")).await.unwrap_err();
    assert!(
        matches!(error, LlmError::Http { status: 400, .. }),
        "{error:?}"
    );
    assert_eq!(server.stats().by_model, counts(&[("primary", 1)]));
}

#[tokio::test]
async fn non_eligible_fallback_error_stops_the_chain() {
    let server = server(&[("primary", &[503]), ("b1", &[400])]).await;
    let client = ChatClient::new(server.base_url(), None, config(&["b1", "b2"])).unwrap();
    let error = client.chat(&request("primary")).await.unwrap_err();
    let LlmError::RoutesExhausted { failures } = &error else {
        panic!("expected RoutesExhausted, got {error:?}");
    };
    assert_eq!(failures.len(), 2);
    assert!(!error.is_retryable());
    assert_eq!(
        server.stats().by_model,
        counts(&[("primary", 2), ("b1", 1)])
    );
}

#[tokio::test]
async fn no_fallbacks_preserves_plain_error() {
    let server = server(&[("primary", &[503])]).await;
    let client = ChatClient::new(server.base_url(), None, config(&[])).unwrap();
    let error = client.chat(&request("primary")).await.unwrap_err();
    assert!(matches!(
        error,
        LlmError::RateLimited { .. } | LlmError::Http { status: 503, .. }
    ));
    assert_eq!(server.stats().by_model, counts(&[("primary", 2)]));
}

#[tokio::test]
async fn fallback_list_skips_primary_and_duplicates() {
    let server = server(&[("primary", &[502])]).await;
    let client = ChatClient::new(
        server.base_url(),
        None,
        config(&["primary", "backup", " backup "]),
    )
    .unwrap();
    assert_eq!(client.fallback_routes(), ["primary", "backup"]);
    let response = client.chat(&request("primary")).await.unwrap();
    assert_eq!(response.fallback_route.as_deref(), Some("backup"));
    assert_eq!(
        server.stats().by_model,
        counts(&[("primary", 2), ("backup", 1)])
    );
}

#[tokio::test]
async fn per_call_fallbacks_override_configured_routes() {
    let server = server(&[("primary", &[503])]).await;
    let client = ChatClient::new(server.base_url(), None, config(&["configured"])).unwrap();
    let response = client
        .chat_with_fallbacks(&request("primary"), &["override".into()], None)
        .await
        .unwrap();
    assert_eq!(response.fallback_route.as_deref(), Some("override"));
    assert_eq!(
        server.stats().by_model,
        counts(&[("primary", 2), ("override", 1)])
    );
    // An empty per-call list disables failover for that call.
    let error = client
        .chat_with_fallbacks(&request("primary"), &[], Some(Duration::from_secs(5)))
        .await
        .unwrap_err();
    assert!(!matches!(error, LlmError::RoutesExhausted { .. }));
}

#[test]
fn invalid_fallback_route_is_rejected_at_construction() {
    for bad in ["", "  ", "free", "Local"] {
        let error = ChatClient::new("http://127.0.0.1:9/v1", None, config(&[bad])).unwrap_err();
        assert!(matches!(error, LlmError::InvalidRequest(_)), "{bad:?}");
    }
}

#[tokio::test]
async fn overall_deadline_is_divided_across_a_three_entry_chain() {
    // Every route is slower than the whole budget; without a deadline this would take
    // routes x attempts x the per-attempt timeout.
    let server = MockServer::start(MockConfig {
        latency_ms: 5_000,
        ..Default::default()
    })
    .await
    .unwrap();
    let client = ChatClient::new(server.base_url(), None, config(&[])).unwrap();
    let started = std::time::Instant::now();
    let error = client
        .chat_with_deadline(
            &request("primary"),
            &["second".to_string(), "third".to_string()],
            std::time::Instant::now() + Duration::from_millis(900),
        )
        .await
        .unwrap_err();
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_millis(800), "{elapsed:?}");
    assert!(elapsed < Duration::from_millis(2_500), "{elapsed:?}");
    let LlmError::RoutesExhausted { failures } = &error else {
        panic!("expected exhausted routes, got {error:?}");
    };
    let routes: Vec<_> = failures.iter().map(|f| f.route.as_str()).collect();
    assert_eq!(routes, ["primary", "second", "third"]);
    assert!(
        failures
            .iter()
            .all(|f| matches!(f.error, LlmError::Timeout))
    );
    // Each entry received a share of the budget: all three were actually attempted.
    let by_model = server.stats().by_model;
    for route in routes {
        assert!(by_model.get(route).is_some_and(|&n| n >= 1), "{route}");
    }
}

#[tokio::test]
async fn deadline_leaves_the_remaining_budget_to_later_entries() {
    // A fast failure on the primary does not waste its share: the fallback still answers.
    let server = MockServer::start(MockConfig {
        latency_ms: 150,
        route_status: [("primary".to_string(), vec![503])].into(),
        ..Default::default()
    })
    .await
    .unwrap();
    let client = ChatClient::new(server.base_url(), None, config(&[])).unwrap();
    let response = client
        .chat_with_deadline(
            &request("primary"),
            &["second".to_string()],
            std::time::Instant::now() + Duration::from_millis(2_000),
        )
        .await
        .unwrap();
    assert_eq!(response.fallback_route.as_deref(), Some("second"));
    // An expired deadline makes no request at all.
    let before = server.stats().requests_total;
    let error = client
        .chat_with_deadline(&request("primary"), &[], std::time::Instant::now())
        .await
        .unwrap_err();
    assert!(matches!(error, LlmError::Timeout), "{error:?}");
    assert_eq!(server.stats().requests_total, before);
}
