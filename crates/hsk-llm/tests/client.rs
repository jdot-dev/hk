use futures_util::StreamExt;
use hsk_llm::*;
use hsk_mock::{FaultConfig, MockConfig, MockServer, MockToolCall, ScriptResponse};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

// Keep the bounded load test separate from the other client tests.
static TEST_LOCK: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

fn request() -> ChatRequest {
    ChatRequest {
        model: "mock".into(),
        messages: vec![Message::User {
            content: "hello world".into(),
        }],
        tools: vec![],
        temperature: None,
        max_tokens: None,
    }
}
fn config() -> ClientConfig {
    ClientConfig {
        timeout: Duration::from_secs(10),
        retry: RetryPolicy {
            max_attempts: 3,
            base_ms: 1,
            max_ms: 2,
            ..Default::default()
        },
        ..Default::default()
    }
}
fn client(url: &str) -> ChatClient {
    ChatClient::new(url, None, config()).unwrap()
}
fn calls() -> Vec<MockToolCall> {
    vec![
        MockToolCall {
            id: "call_1".into(),
            name: "read_file".into(),
            arguments: r#"{"path":"hé🙂.txt"}"#.into(),
        },
        MockToolCall {
            id: "call_2".into(),
            name: "list_dir".into(),
            arguments: r#"{"path":"."}"#.into(),
        },
    ]
}

#[tokio::test]
async fn round_trip_usage_and_turn_script() {
    let _test_guard = TEST_LOCK.read().await;
    let server = MockServer::start(MockConfig {
        script: vec![
            ScriptResponse::Text {
                content: "first turn".into(),
            },
            ScriptResponse::Text {
                content: "second turn".into(),
            },
        ],
        default_answer: "finished".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    let client = client(server.base_url());
    let mut req = request();
    for text in ["first turn", "second turn", "finished"] {
        let response = client.chat(&req).await.unwrap();
        assert_eq!(
            response.message,
            Message::Assistant {
                content: Some(text.into()),
                tool_calls: vec![]
            }
        );
        assert_eq!(response.finish_reason, "stop");
        assert_eq!(
            response.usage.as_ref().unwrap().completion_tokens,
            text.split_whitespace().count() as u64
        );
        req.messages.push(response.message);
    }
    assert_eq!(server.stats().requests_total, 3);
    assert_eq!(server.stats().by_status[&200], 3);
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let models: serde_json::Value = http
        .get(format!("{}/models", server.base_url()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(models["data"][0]["id"], "mock");
    let stats: hsk_mock::MockStats = http
        .get(format!(
            "{}/stats",
            server.base_url().trim_end_matches("/v1")
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stats.requests_total, 3);
}
#[tokio::test]
async fn tool_calls_null_content_and_wire_serialization() {
    let _test_guard = TEST_LOCK.read().await;
    let server = MockServer::start(MockConfig {
        script: vec![ScriptResponse::ToolCalls {
            tool_calls: calls(),
        }],
        ..Default::default()
    })
    .await
    .unwrap();
    let result = client(server.base_url()).chat(&request()).await.unwrap();
    let Message::Assistant {
        content,
        tool_calls,
    } = result.message
    else {
        panic!("expected assistant")
    };
    assert_eq!(content, None);
    assert_eq!(tool_calls.len(), 2);
    assert_eq!(tool_calls[0].arguments, calls()[0].arguments);
    assert_eq!(result.finish_reason, "tool_calls");
    let msg = Message::Assistant {
        content: None,
        tool_calls,
    };
    let wire = serde_json::to_value(&msg).unwrap();
    assert!(wire["content"].is_null());
    assert_eq!(wire["tool_calls"][0]["function"]["name"], "read_file");
    assert_eq!(serde_json::from_value::<Message>(wire).unwrap(), msg);
    let def = ToolDef {
        name: "read_file".into(),
        description: "Read".into(),
        parameters: serde_json::json!({"type":"object"}),
    };
    let wire = serde_json::to_value(&def).unwrap();
    assert_eq!(wire["type"], "function");
    assert_eq!(wire["function"]["name"], "read_file");
    assert_eq!(serde_json::from_value::<ToolDef>(wire).unwrap(), def);
}
#[tokio::test]
async fn streaming_text_crlf_comments_fragments_and_optional_usage() {
    let _test_guard = TEST_LOCK.read().await;
    for include_usage in [false, true] {
        let text = "Hello hé🙂 streaming world";
        let server = MockServer::start(MockConfig {
            default_answer: text.into(),
            include_usage,
            sse_fragment_bytes: 1,
            sse_crlf_comments: true,
            ..Default::default()
        })
        .await
        .unwrap();
        let events = client(server.base_url())
            .chat_stream(&request())
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        let mut assembled = String::new();
        let mut done = 0;
        for event in events {
            match event.unwrap() {
                StreamEvent::TextDelta(s) => assembled.push_str(&s),
                StreamEvent::Done {
                    finish_reason,
                    usage,
                } => {
                    done += 1;
                    assert_eq!(finish_reason, "stop");
                    assert_eq!(usage.is_some(), include_usage);
                    if let Some(u) = usage {
                        assert_eq!(u.total_tokens, 6);
                    }
                }
                _ => panic!("unexpected tool call"),
            }
        }
        assert_eq!(assembled, text);
        assert_eq!(done, 1);
        assert_eq!(server.stats().streaming_requests, 1);
    }
}
#[tokio::test]
async fn streaming_interleaved_tool_calls() {
    let _test_guard = TEST_LOCK.read().await;
    let server = MockServer::start(MockConfig {
        script: vec![ScriptResponse::ToolCalls {
            tool_calls: calls(),
        }],
        sse_fragment_bytes: 2,
        ..Default::default()
    })
    .await
    .unwrap();
    let mut stream = client(server.base_url())
        .chat_stream(&request())
        .await
        .unwrap();
    let mut assembled: BTreeMap<usize, (String, String, String)> = BTreeMap::new();
    let mut done = false;
    while let Some(event) = stream.next().await {
        match event.unwrap() {
            StreamEvent::ToolCallDelta {
                index,
                id,
                name,
                arguments_delta,
            } => {
                let call = assembled.entry(index).or_default();
                if let Some(id) = id {
                    call.0.push_str(&id);
                }
                if let Some(name) = name {
                    call.1.push_str(&name);
                }
                call.2.push_str(&arguments_delta);
            }
            StreamEvent::Done {
                finish_reason,
                usage,
            } => {
                assert_eq!(finish_reason, "tool_calls");
                assert!(usage.is_some());
                done = true;
            }
            _ => panic!("unexpected text"),
        }
    }
    assert!(done);
    assert_eq!(assembled.len(), 2);
    for (i, call) in calls().into_iter().enumerate() {
        assert_eq!(assembled[&i], (call.id, call.name, call.arguments));
    }
}
#[tokio::test]
async fn retries_429_honor_retry_after_and_500_attempts() {
    let _test_guard = TEST_LOCK.read().await;
    let server = MockServer::start(MockConfig {
        status_sequence: vec![429, 500, 200],
        faults: FaultConfig {
            retry_after_secs: 1,
            ..Default::default()
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let before = Instant::now();
    client(server.base_url()).chat(&request()).await.unwrap();
    assert!(before.elapsed() >= Duration::from_secs(1));
    let stats = server.stats();
    assert_eq!(stats.requests_total, 3);
    assert_eq!(stats.by_status[&429], 1);
    assert_eq!(stats.by_status[&500], 1);
    assert_eq!(stats.by_status[&200], 1);
}
#[tokio::test]
async fn streaming_retries_before_successful_headers_only() {
    let _test_guard = TEST_LOCK.read().await;
    let server = MockServer::start(MockConfig {
        status_sequence: vec![500, 200],
        faults: FaultConfig {
            disconnect_probability: 1.0,
            ..Default::default()
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let events = client(server.base_url())
        .chat_stream(&request())
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Ok(StreamEvent::TextDelta(_))))
    );
    assert!(matches!(events.last().unwrap(), Err(LlmError::Connect(_))));
    assert_eq!(server.stats().requests_total, 2);
}
#[tokio::test]
async fn no_retry_400_and_exhausted_500_and_429() {
    let _test_guard = TEST_LOCK.read().await;
    for status in [400, 500, 429] {
        let server = MockServer::start(MockConfig {
            status_sequence: vec![status; 5],
            ..Default::default()
        })
        .await
        .unwrap();
        let error = client(server.base_url())
            .chat(&request())
            .await
            .unwrap_err();
        assert_eq!(
            server.stats().requests_total,
            if status == 400 { 1 } else { 3 }
        );
        assert_eq!(error.is_retryable(), status != 400);
        if status == 429 {
            assert!(matches!(
                error,
                LlmError::RateLimited {
                    retry_after_ms: Some(0)
                }
            ));
        } else {
            assert!(matches!(error,LlmError::Http{status:s,..} if s==status));
        }
    }
}
#[tokio::test]
async fn request_and_stream_timeouts() {
    let _test_guard = TEST_LOCK.read().await;
    let server = MockServer::start(MockConfig {
        latency_ms: 2000,
        ..Default::default()
    })
    .await
    .unwrap();
    let cfg = ClientConfig {
        timeout: Duration::from_millis(500),
        ..config()
    };
    let client = ChatClient::new(server.base_url(), None, cfg.clone()).unwrap();
    assert!(matches!(
        client.chat(&request()).await,
        Err(LlmError::Timeout)
    ));
    let server = MockServer::start(MockConfig {
        tokens_per_second: 1,
        ..Default::default()
    })
    .await
    .unwrap();
    let client = ChatClient::new(server.base_url(), None, cfg).unwrap();
    let events = client
        .chat_stream(&request())
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await;
    assert!(matches!(events.last().unwrap(), Err(LlmError::Timeout)));
    assert_eq!(server.stats().requests_total, 1);
}
#[tokio::test]
async fn no_retry_after_stream_begins_and_disconnect_is_typed() {
    let _test_guard = TEST_LOCK.read().await;
    let server = MockServer::start(MockConfig {
        faults: FaultConfig {
            disconnect_probability: 1.0,
            ..Default::default()
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let events = client(server.base_url())
        .chat_stream(&request())
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Ok(StreamEvent::TextDelta(_))))
    );
    assert!(matches!(events.last().unwrap(), Err(LlmError::Connect(_))));
    assert_eq!(server.stats().requests_total, 1);
}
#[tokio::test]
async fn credentials_never_appear_in_debug_or_errors() {
    let _test_guard = TEST_LOCK.read().await;
    let key = "super-secret-token-98765";
    // A local raw server deliberately echoes the credential in its error body.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = vec![0; 8192];
        let _ = stream.read(&mut buf).await.unwrap();
        let response = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            key.len(),
            key
        );
        stream.write_all(response.as_bytes()).await.unwrap();
    });
    let client = ChatClient::new(&url, Some(key.into()), config()).unwrap();
    assert!(!format!("{client:?}").contains(key));
    let error = client.chat(&request()).await.unwrap_err();
    assert!(!error.to_string().contains(key));
    assert!(!format!("{error:?}").contains(key));
    task.await.unwrap();
    let error = ChatClient::new(key, Some(key.into()), config()).unwrap_err();
    assert!(!error.to_string().contains(key));
    let server = MockServer::start(MockConfig::default()).await.unwrap();
    let bad_key = "secret\ninvalid-header";
    let error = ChatClient::new(server.base_url(), Some(bad_key.into()), config())
        .unwrap()
        .chat(&request())
        .await
        .unwrap_err();
    assert!(!format!("{error:?} {error}").contains("secret"));
}
#[tokio::test]
async fn seeded_faults_are_reproducible() {
    let _test_guard = TEST_LOCK.read().await;
    async fn sequence(seed: u64) -> Vec<u16> {
        let server = MockServer::start(MockConfig {
            faults: FaultConfig {
                seed,
                rate_limit_probability: 0.3,
                server_error_probability: 0.4,
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut statuses = vec![];
        for _ in 0..30 {
            let res = http
                .post(format!("{}/chat/completions", server.base_url()))
                .json(&request())
                .send()
                .await
                .unwrap();
            statuses.push(res.status().as_u16());
            let _ = res.bytes().await.unwrap();
        }
        assert_eq!(server.stats().requests_total, 30);
        statuses
    }
    let a = sequence(42).await;
    assert_eq!(a, sequence(42).await);
    assert_ne!(a, sequence(43).await);
    for status in [200, 429, 500] {
        assert!(a.contains(&status));
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sixty_four_concurrent_requests() {
    let _test_guard = TEST_LOCK.write().await;
    let server = MockServer::start(MockConfig {
        latency_ms: 200,
        ..Default::default()
    })
    .await
    .unwrap();
    let client = client(server.base_url());
    let req = request();
    let results = futures_util::future::join_all((0..64).map(|_| client.chat(&req))).await;
    assert!(results.iter().all(Result::is_ok));
    let stats = server.stats();
    assert_eq!(stats.requests_total, 64);
    assert_eq!(stats.by_status[&200], 64);
    assert!(
        (1..=64).contains(&stats.peak_concurrent_requests),
        "{stats:?}"
    );
    eprintln!(
        "64-request peak concurrency: {}",
        stats.peak_concurrent_requests
    );
}

#[tokio::test]
async fn connection_failures_retry_before_headers() {
    let _test_guard = TEST_LOCK.read().await;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        for attempt in 0..3 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 8192];
            let _ = socket.read(&mut request).await.unwrap();
            if attempt < 2 {
                drop(socket);
                continue;
            }
            let body = r#"{"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#;
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).as_bytes()).await.unwrap();
        }
        3
    });
    let response = tokio::time::timeout(Duration::from_secs(2), client(&url).chat(&request()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.usage, None);
    assert_eq!(task.await.unwrap(), 3);
}

// Serve exactly the supplied response bytes, without depending on mock normalization.
async fn raw_response(
    status: &str,
    headers: &str,
    body: &str,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let wire = format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let task = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = vec![0; 8192];
        assert!(socket.read(&mut buf).await.unwrap() > 0);
        socket.write_all(wire.as_bytes()).await.unwrap();
    });
    (url, task)
}

#[tokio::test]
async fn optional_response_fields_accept_null_and_missing() {
    for body in [
        r#"{"choices":[{"message":{"role":"assistant","content":null,"tool_calls":null},"finish_reason":null}]}"#,
        r#"{"choices":[{"message":{"role":"assistant"}}]}"#,
    ] {
        let (url, server) = raw_response("200 OK", "", body).await;
        let response = client(&url).chat(&request()).await.unwrap();
        assert_eq!(response.finish_reason, "stop");
        assert_eq!(
            response.message,
            Message::Assistant {
                content: None,
                tool_calls: vec![]
            }
        );
        server.await.unwrap();
    }
}

#[tokio::test]
async fn stream_optional_fields_and_done_at_eof() {
    for delta in [
        r#"{"delta":null}"#,
        "{}",
        r#"{"delta":{"content":null,"tool_calls":null}}"#,
        r#"{"delta":{"tool_calls":[{"index":null,"function":{"name":"read_file"}}]}}"#,
        r#"{"delta":{"tool_calls":[{"function":{"name":"read_file"}}]}}"#,
    ] {
        for ending in ["data: [DONE]", "data: [DONE]\n"] {
            let body = format!("data: {{\"choices\":[{delta}]}}\n\n{ending}");
            let (url, server) =
                raw_response("200 OK", "Content-Type: text/event-stream\r\n", &body).await;
            let events = client(&url)
                .chat_stream(&request())
                .await
                .unwrap()
                .collect::<Vec<_>>()
                .await;
            assert!(events.iter().all(Result::is_ok), "{events:?}");
            assert!(
                matches!(events.last(), Some(Ok(StreamEvent::Done { finish_reason, .. })) if finish_reason == "stop")
            );
            if delta.contains("function") {
                assert!(matches!(
                    events[0],
                    Ok(StreamEvent::ToolCallDelta { index: 0, .. })
                ));
            }
            server.await.unwrap();
        }
    }
}

#[tokio::test]
async fn excessive_retry_after_returns_without_waiting() {
    for status in ["429 Too Many Requests", "503 Service Unavailable"] {
        let (url, server) = raw_response(status, "Retry-After: 3600\r\n", "{}").await;
        let response =
            tokio::time::timeout(Duration::from_secs(1), client(&url).chat(&request())).await;
        assert!(
            matches!(
                response,
                Ok(Err(LlmError::RateLimited {
                    retry_after_ms: Some(3_600_000)
                }))
            ),
            "{response:?}"
        );
        server.await.unwrap();
    }
}

#[test]
fn timeouts_are_retryable() {
    assert!(LlmError::Timeout.is_retryable());
}

#[tokio::test]
async fn malformed_auth_header_is_not_retryable() {
    let server = MockServer::start(MockConfig::default()).await.unwrap();
    let error = ChatClient::new(server.base_url(), Some("private\nkey".into()), config())
        .unwrap()
        .chat(&request())
        .await
        .unwrap_err();
    assert!(!error.is_retryable(), "{error:?}");
    assert!(!format!("{error:?} {error}").contains("private"));
    assert_eq!(server.stats().requests_total, 0);
}

#[tokio::test]
async fn retry_after_on_503_is_honored_and_configurable() {
    let server = MockServer::start(MockConfig {
        status_sequence: vec![503, 200],
        faults: FaultConfig {
            retry_after_secs: 1,
            ..Default::default()
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let start = Instant::now();
    client(server.base_url()).chat(&request()).await.unwrap();
    assert!(start.elapsed() >= Duration::from_secs(1));
    assert_eq!(server.stats().requests_total, 2);
    let server = MockServer::start(MockConfig {
        status_sequence: vec![503, 200],
        faults: FaultConfig {
            retry_after_secs: 1,
            ..Default::default()
        },
        ..Default::default()
    })
    .await
    .unwrap();
    let mut cfg = config();
    cfg.retry.max_retry_after_ms = 500;
    let response = ChatClient::new(server.base_url(), None, cfg)
        .unwrap()
        .chat(&request())
        .await;
    assert!(matches!(
        response,
        Err(LlmError::RateLimited {
            retry_after_ms: Some(1000)
        })
    ));
    assert_eq!(server.stats().requests_total, 1);
}

#[tokio::test]
async fn tls_connect_deadline_is_classified_as_connect() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cfg = ClientConfig {
        connect_timeout: Duration::from_millis(100),
        timeout: Duration::from_secs(2),
        retry: RetryPolicy {
            max_attempts: 1,
            ..Default::default()
        },
        ..Default::default()
    };
    let http = ChatClient::new(
        &format!("https://{}/v1", listener.local_addr().unwrap()),
        None,
        cfg,
    )
    .unwrap();
    // Retain the listener without completing TLS; no external network or timing race.
    let error = http.chat(&request()).await.unwrap_err();
    assert!(matches!(error, LlmError::Connect(_)), "{error:?}");
    assert!(error.is_retryable());
}

#[tokio::test]
async fn proxy_environment_is_ignored_by_default() {
    if std::env::var_os("HSK_PROXY_TEST_CHILD").is_none() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        let output = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "proxy_environment_is_ignored_by_default",
                "--nocapture",
            ])
            .env("HSK_PROXY_TEST_CHILD", "1")
            .env("HTTP_PROXY", &proxy)
            .env("HTTPS_PROXY", &proxy)
            .env("ALL_PROXY", &proxy)
            .env("http_proxy", &proxy)
            .env("https_proxy", &proxy)
            .env("all_proxy", &proxy)
            .env("NO_PROXY", "")
            .env("no_proxy", "")
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let server = MockServer::start(MockConfig::default()).await.unwrap();
    let cfg = ClientConfig {
        timeout: Duration::from_millis(500),
        retry: RetryPolicy {
            max_attempts: 1,
            ..Default::default()
        },
        ..Default::default()
    };
    let http = ChatClient::new(server.base_url(), None, cfg.clone()).unwrap();
    http.chat(&request()).await.unwrap();
    let http = ChatClient::new(
        server.base_url(),
        None,
        ClientConfig {
            use_system_proxy: true,
            ..cfg
        },
    )
    .unwrap();
    assert!(http.chat(&request()).await.is_err());
    assert_eq!(server.stats().requests_total, 1);
}

#[tokio::test]
async fn response_exposes_served_model() {
    let _guard = TEST_LOCK.read().await;
    let server = MockServer::start(MockConfig::default()).await.unwrap();
    let response = client(server.base_url()).chat(&request()).await.unwrap();
    assert_eq!(serde_json::to_value(response).unwrap()["model"], "mock");
}

#[tokio::test]
async fn cost_words_never_reach_chat_transport() {
    let _guard = TEST_LOCK.read().await;
    let mock = MockServer::start(MockConfig::default()).await.unwrap();
    for id in ["free", "local", "paid", "unknown", ""] {
        let mut req = request();
        req.model = id.into();
        assert!(client(mock.base_url()).chat(&req).await.is_err(), "{id}");
    }
    assert_eq!(mock.stats().requests_total, 0);
}
