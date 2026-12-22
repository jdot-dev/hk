//! Scriptable, asynchronous OpenAI Chat Completions mock for tests and load benches.
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, State, rejection::JsonRejection},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{net::TcpListener, task::JoinHandle};

/// A scripted function invocation with raw JSON arguments.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MockToolCall {
    /// Stable invocation identifier.
    pub id: String,
    /// Function name.
    pub name: String,
    /// Raw JSON arguments.
    pub arguments: String,
}
/// Response selected by the count of assistant messages in a conversation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ScriptResponse {
    /// Plain assistant text.
    Text {
        /// Assistant content.
        content: String,
    },
    /// Exact non-streaming envelope for protocol edge cases, including omitted fields.
    Raw {
        /// Complete JSON response body.
        body: Value,
    },
    /// Exact SSE bytes for protocol edge cases, including EOF without a blank line.
    RawStream {
        /// Complete event-stream body.
        body: String,
    },
    /// One or more function calls with null assistant content.
    ToolCalls {
        /// Function invocations.
        tool_calls: Vec<MockToolCall>,
    },
}
/// Seeded, independent fault probabilities, each in the inclusive range 0..=1.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FaultConfig {
    /// Seed used with the request admission ordinal.
    pub seed: u64,
    /// Probability of HTTP 429.
    pub rate_limit_probability: f64,
    /// Probability of HTTP 500 when no 429 was selected.
    pub server_error_probability: f64,
    /// Probability of ending SSE before its terminal event.
    pub disconnect_probability: f64,
    /// Retry-After header in whole seconds.
    pub retry_after_secs: u64,
}
/// Mock behavior; defaults produce immediate successful responses.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MockConfig {
    /// Model metadata advertised by the fake live catalog.
    pub models: Vec<serde_json::Value>,
    /// Delay before response headers, in milliseconds.
    pub latency_ms: u64,
    /// Whitespace completion tokens per second in either mode; zero disables pacing.
    pub tokens_per_second: u32,
    /// Ordered responses indexed by assistant-message count.
    pub script: Vec<ScriptResponse>,
    /// Text returned after the script is exhausted.
    pub default_answer: String,
    /// Reproducible faults by request ordinal (arrival order under concurrency).
    pub faults: FaultConfig,
    /// Optional status overrides by request ordinal, useful for retry tests.
    pub status_sequence: Vec<u16>,
    /// Include deterministic usage in responses and a separate final SSE chunk.
    pub include_usage: bool,
    /// Maximum bytes per yielded SSE body fragment; zero leaves events intact.
    pub sse_fragment_bytes: usize,
    /// Use CRLF line endings and include SSE comments.
    pub sse_crlf_comments: bool,
    /// Per-model status sequences for route-failover tests, indexed by that model's own request
    /// ordinal; the last entry repeats, so `[503]` always fails. Overrides `status_sequence` and faults.
    pub route_status: BTreeMap<String, Vec<u16>>,
}
impl Default for MockConfig {
    fn default() -> Self {
        Self {
            models: vec![json!({"id":"mock","object":"model","owned_by":"hsk"})],
            latency_ms: 0,
            tokens_per_second: 0,
            script: vec![],
            default_answer: "mock final answer".into(),
            faults: FaultConfig::default(),
            status_sequence: vec![],
            include_usage: true,
            sse_fragment_bytes: 0,
            sse_crlf_comments: false,
            route_status: BTreeMap::new(),
        }
    }
}
/// Snapshot of chat endpoint counters; stats/model requests are not counted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MockStats {
    /// Total admitted chat requests including injected failures.
    pub requests_total: u64,
    /// Counts by emitted HTTP status.
    pub by_status: BTreeMap<u16, u64>,
    /// Highest simultaneous active chat request count.
    pub peak_concurrent_requests: u64,
    /// Chat requests asking for SSE, including failures.
    pub streaming_requests: u64,
    /// Currently active requests, including streaming bodies.
    pub active_requests: u64,
    /// Admitted chat requests by requested `model`, including failures.
    #[serde(default)]
    pub by_model: BTreeMap<String, u64>,
}
struct Shared {
    cfg: MockConfig,
    total: AtomicU64,
    active: AtomicU64,
    peak: AtomicU64,
    streaming: AtomicU64,
    statuses: [AtomicU64; 600],
    models: Mutex<BTreeMap<String, u64>>,
    shutdown: tokio::sync::watch::Sender<bool>,
}
impl Shared {
    fn stats(&self) -> MockStats {
        MockStats {
            requests_total: self.total.load(Ordering::Relaxed),
            by_status: self
                .statuses
                .iter()
                .enumerate()
                .filter_map(|(i, n)| {
                    let n = n.load(Ordering::Relaxed);
                    (n > 0).then_some((i as u16, n))
                })
                .collect(),
            peak_concurrent_requests: self.peak.load(Ordering::Relaxed),
            streaming_requests: self.streaming.load(Ordering::Relaxed),
            active_requests: self.active.load(Ordering::Relaxed),
            by_model: self.model_counts().clone(),
        }
    }
    // Counters stay valid even if a holder panicked, so recover the guard from poisoning.
    fn model_counts(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, u64>> {
        self.models.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// Record a request for `model`, returning that model's zero-based request ordinal.
    fn admit_model(&self, model: &str) -> u64 {
        let mut counts = self.model_counts();
        let n = counts.entry(model.to_owned()).or_insert(0);
        *n += 1;
        *n - 1
    }
}
struct Active(Arc<Shared>, bool);
impl Active {
    fn status(&mut self, status: u16) {
        self.0.statuses[status as usize].fetch_add(1, Ordering::Relaxed);
        self.1 = true;
    }
}
impl Drop for Active {
    fn drop(&mut self) {
        if !self.1 {
            self.0.statuses[499].fetch_add(1, Ordering::Relaxed);
        }
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}
/// Startup/configuration errors.
#[derive(Debug, thiserror::Error)]
pub enum MockError {
    /// Invalid configuration.
    #[error("invalid mock configuration: {0}")]
    Config(String),
    /// Loopback listener could not be created.
    #[error("mock listener: {0}")]
    Io(#[from] std::io::Error),
}
/// Factory for loopback mock servers.
pub struct MockServer;
/// Running server; dropping the handle stops accepting and terminates connections.
pub struct MockHandle {
    base_url: String,
    shared: Arc<Shared>,
    task: JoinHandle<()>,
}
impl MockHandle {
    /// OpenAI-compatible base URL ending in /v1.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }
    /// Read counters without blocking requests.
    pub fn stats(&self) -> MockStats {
        self.shared.stats()
    }
}
impl Drop for MockHandle {
    fn drop(&mut self) {
        self.shared.shutdown.send_replace(true);
        self.task.abort();
    }
}
impl MockServer {
    /// Start a mock on an ephemeral loopback port.
    pub async fn start(cfg: MockConfig) -> Result<MockHandle, MockError> {
        Self::start_on_port(cfg, 0).await
    }
    /// Start a mock on the specified loopback port (zero selects an ephemeral port).
    pub async fn start_on_port(cfg: MockConfig, port: u16) -> Result<MockHandle, MockError> {
        for p in [
            cfg.faults.rate_limit_probability,
            cfg.faults.server_error_probability,
            cfg.faults.disconnect_probability,
        ] {
            if !(0.0..=1.0).contains(&p) {
                return Err(MockError::Config(
                    "fault probabilities must be in 0..=1".into(),
                ));
            }
        }
        if cfg
            .status_sequence
            .iter()
            .chain(cfg.route_status.values().flatten())
            .any(|s| !(200..600).contains(s))
        {
            return Err(MockError::Config(
                "status overrides must be in 200..600".into(),
            ));
        }
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await?;
        let base_url = format!("http://{}/v1", listener.local_addr()?);
        let shared = Arc::new(Shared {
            cfg,
            total: AtomicU64::new(0),
            active: AtomicU64::new(0),
            peak: AtomicU64::new(0),
            streaming: AtomicU64::new(0),
            statuses: std::array::from_fn(|_| AtomicU64::new(0)),
            models: Mutex::new(BTreeMap::new()),
            shutdown: tokio::sync::watch::channel(false).0,
        });
        let router = Router::new()
            .route("/v1/chat/completions", post(chat))
            .route(
                "/v1/models",
                get(|State(s): State<Arc<Shared>>| async move {
                    Json(json!({"object":"list","data":s.cfg.models}))
                }),
            )
            .route(
                "/stats",
                get(|State(s): State<Arc<Shared>>| async move { Json(s.stats()) }),
            )
            .layer(DefaultBodyLimit::max(32 * 1024 * 1024))
            .with_state(shared.clone());
        // Axum spawns connection tasks; graceful shutdown signals those tasks on handle drop.
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = shutdown_rx.await;
                })
                .await;
        });
        let task = tokio::spawn(async move {
            let _sender = shutdown_tx;
            let _ = server_task.await;
        });
        Ok(MockHandle {
            base_url,
            shared,
            task,
        })
    }
}
fn sample(seed: u64, ordinal: u64, lane: u64) -> f64 {
    let mut n = seed
        .wrapping_add(ordinal.wrapping_mul(0x9e3779b97f4a7c15))
        .wrapping_add(lane.wrapping_mul(0xbf58476d1ce4e5b9));
    n = (n ^ (n >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    n = (n ^ (n >> 27)).wrapping_mul(0x94d049bb133111eb);
    n ^= n >> 31;
    (n >> 11) as f64 / ((1u64 << 53) as f64)
}
// Keep all original whitespace while producing one piece per reported token.
fn pieces(s: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut word = false;
    let mut whitespace = false;
    for (index, ch) in s.char_indices() {
        if !ch.is_whitespace() && whitespace && word {
            parts.push(s[start..index].to_owned());
            start = index;
            word = false;
        }
        whitespace = ch.is_whitespace();
        word |= !whitespace;
    }
    if start < s.len() {
        parts.push(s[start..].to_owned());
    }
    parts
}
async fn chat(State(s): State<Arc<Shared>>, req: Result<Json<Value>, JsonRejection>) -> Response {
    let ordinal = s.total.fetch_add(1, Ordering::Relaxed);
    let active = s.active.fetch_add(1, Ordering::Relaxed) + 1;
    s.peak.fetch_max(active, Ordering::Relaxed);
    let mut guard = Active(s.clone(), false);
    let req = match req {
        Ok(Json(req)) => req,
        Err(error) => {
            guard.status(error.status().as_u16());
            return error.into_response();
        }
    };
    let streaming = req["stream"].as_bool().unwrap_or(false);
    let model = req["model"].as_str().unwrap_or_default();
    let model_ordinal = s.admit_model(model);
    let route_status = s.cfg.route_status.get(model).and_then(|seq| {
        seq.get(model_ordinal as usize)
            .or_else(|| seq.last())
            .copied()
    });
    if streaming {
        s.streaming.fetch_add(1, Ordering::Relaxed);
    }
    let mut shutdown = s.shutdown.subscribe();
    if *shutdown.borrow() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    tokio::select! {
        _ = shutdown.changed() => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        _ = tokio::time::sleep(Duration::from_millis(s.cfg.latency_ms)) => {},
    }
    let f = &s.cfg.faults;
    let status = route_status
        .or_else(|| s.cfg.status_sequence.get(ordinal as usize).copied())
        .unwrap_or_else(|| {
            if sample(f.seed, ordinal, 0) < f.rate_limit_probability {
                429
            } else if sample(f.seed, ordinal, 1) < f.server_error_probability {
                500
            } else {
                200
            }
        });
    if status != 200 {
        guard.status(status);
        let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let mut response = (
            code,
            Json(json!({"error":{"message":"injected mock failure"}})),
        )
            .into_response();
        if matches!(status, 429 | 503)
            && let Ok(value) = f.retry_after_secs.to_string().parse()
        {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        return response;
    }
    let messages = req["messages"].as_array().cloned().unwrap_or_default();
    let turn = messages.iter().filter(|m| m["role"] == "assistant").count();
    let response = s
        .cfg
        .script
        .get(turn)
        .cloned()
        .unwrap_or_else(|| ScriptResponse::Text {
            content: s.cfg.default_answer.clone(),
        });
    let (message, finish, completion) = match &response {
        ScriptResponse::Raw { body } => {
            guard.status(200);
            return Json(body.clone()).into_response();
        }
        ScriptResponse::RawStream { body } => {
            guard.status(200);
            return ([(header::CONTENT_TYPE, "text/event-stream")], body.clone()).into_response();
        }
        ScriptResponse::Text { content } => (
            json!({"role":"assistant","content":content}),
            "stop",
            content.split_whitespace().count(),
        ),
        ScriptResponse::ToolCalls { tool_calls } => (
            json!({"role":"assistant","content":null,"tool_calls":tool_calls.iter().map(|t|json!({"id":t.id,"type":"function","function":{"name":t.name,"arguments":t.arguments}})).collect::<Vec<_>>()}),
            "tool_calls",
            tool_calls
                .iter()
                .map(|t| t.arguments.split_whitespace().count())
                .sum(),
        ),
    };
    let prompt = messages
        .iter()
        .filter_map(|m| m["content"].as_str())
        .map(|t| t.split_whitespace().count())
        .sum::<usize>();
    let usage = json!({"prompt_tokens":prompt,"completion_tokens":completion,"total_tokens":prompt+completion});
    if !streaming {
        if s.cfg.tokens_per_second > 0 {
            tokio::select! {
                _ = shutdown.changed() => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
                _ = tokio::time::sleep(Duration::from_secs_f64(completion as f64 / f64::from(s.cfg.tokens_per_second))) => {},
            }
        }
        guard.status(200);
        let mut body = json!({"id":"mock-chat","object":"chat.completion","model":"mock","choices":[{"index":0,"message":message,"finish_reason":finish}]});
        if s.cfg.include_usage {
            body["usage"] = usage;
        }
        return Json(body).into_response();
    }
    guard.status(200);
    let mut deltas = vec![json!({"role":"assistant"})];
    match response {
        ScriptResponse::Raw { .. } | ScriptResponse::RawStream { .. } => {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        ScriptResponse::Text { content } => {
            for text in pieces(&content) {
                deltas.push(json!({"content":text}));
            }
        }
        ScriptResponse::ToolCalls { tool_calls } => {
            for (index, t) in tool_calls.iter().enumerate() {
                deltas.push(json!({"tool_calls":[{"index":index,"id":t.id,"type":"function","function":{"name":t.name,"arguments":""}}]}));
            }
            let args: Vec<_> = tool_calls.iter().map(|t| pieces(&t.arguments)).collect();
            for offset in 0..args.iter().map(Vec::len).max().unwrap_or(0) {
                for (index, parts) in args.iter().enumerate() {
                    if let Some(part) = parts.get(offset) {
                        deltas.push(
                            json!({"tool_calls":[{"index":index,"function":{"arguments":part}}]}),
                        );
                    }
                }
            }
        }
    }
    let mut events: Vec<_> = deltas
        .into_iter()
        .map(|delta| {
            let tokens = delta["content"]
                .as_str()
                .map_or(0, |text| text.split_whitespace().count())
                + delta["tool_calls"].as_array().map_or(0, |calls| {
                    calls
                        .iter()
                        .map(|call| {
                            call["function"]["arguments"]
                                .as_str()
                                .map_or(0, |text| text.split_whitespace().count())
                        })
                        .sum::<usize>()
                });
            (
                json!({"choices":[{"index":0,"delta":delta,"finish_reason":null}]}).to_string(),
                tokens,
            )
        })
        .collect();
    let disconnect = sample(f.seed, ordinal, 2) < f.disconnect_probability;
    if disconnect {
        events.truncate(2);
    } else {
        events.push((
            json!({"choices":[{"index":0,"delta":{},"finish_reason":finish}]}).to_string(),
            0,
        ));
        if s.cfg.include_usage {
            events.push((json!({"choices":[],"usage":usage}).to_string(), 0));
        }
        events.push(("[DONE]".into(), 0));
    }
    let cfg = s.cfg.clone();
    let stream = async_stream::stream! {
        let _guard=guard;
        for (event, tokens) in events {
            if *shutdown.borrow() { return; }
            if tokens > 0 && cfg.tokens_per_second>0 {
                tokio::select! {
                    _ = shutdown.changed() => return,
                    _ = tokio::time::sleep(Duration::from_secs_f64(tokens as f64/f64::from(cfg.tokens_per_second))) => {},
                }
            }
            let wire=if cfg.sse_crlf_comments { format!(": mock comment\r\ndata: {event}\r\n\r\n") } else { format!("data: {event}\n\n") };
            let width=if cfg.sse_fragment_bytes==0 { wire.len() } else { cfg.sse_fragment_bytes };
            for part in wire.as_bytes().chunks(width) { yield Ok::<_,std::io::Error>(Bytes::copy_from_slice(part)); }
        }
        if disconnect {
            // Let Hyper flush successful chunks before failing the body transport.
            tokio::task::yield_now().await;
            yield Err(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "injected disconnect"));
        }
    };
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        Body::from_stream(stream),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    #[tokio::test]
    async fn rejects_invalid_configuration() {
        for probability in [-0.1, 1.1, f64::NAN] {
            let cfg = MockConfig {
                faults: FaultConfig {
                    rate_limit_probability: probability,
                    ..Default::default()
                },
                ..Default::default()
            };
            assert!(matches!(
                MockServer::start(cfg).await,
                Err(MockError::Config(_))
            ));
        }
        assert!(matches!(
            MockServer::start(MockConfig {
                status_sequence: vec![600],
                ..Default::default()
            })
            .await,
            Err(MockError::Config(_))
        ));
    }

    #[tokio::test]
    async fn handle_drop_closes_active_stream_and_listener() {
        let server = MockServer::start(MockConfig {
            tokens_per_second: 1,
            ..Default::default()
        })
        .await
        .unwrap();
        let url = server.base_url().to_owned();
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let response = http
            .post(format!("{url}/chat/completions"))
            .json(&json!({"stream":true,"messages":[]}))
            .send()
            .await
            .unwrap();
        let mut body = response.bytes_stream();
        assert!(body.next().await.unwrap().is_ok());
        assert_eq!(server.stats().active_requests, 1);
        drop(server);
        tokio::time::timeout(Duration::from_millis(500), async {
            while body.next().await.is_some() {}
        })
        .await
        .unwrap();
        assert!(http.get(format!("{url}/models")).send().await.is_err());
    }

    #[tokio::test]
    async fn streaming_rate_latency_and_active_stats() {
        let server = MockServer::start(MockConfig {
            latency_ms: 10,
            tokens_per_second: 100,
            default_answer: "abcdefgh".into(),
            ..Default::default()
        })
        .await
        .unwrap();
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let start = std::time::Instant::now();
        let response = http
            .post(format!("{}/chat/completions", server.base_url()))
            .json(&json!({"stream":true,"messages":[]}))
            .send()
            .await
            .unwrap();
        assert!(start.elapsed() >= Duration::from_millis(10));
        assert_eq!(server.stats().active_requests, 1);
        let text = response.text().await.unwrap();
        assert!(text.contains("[DONE]"));
        // One whitespace token at 100 tokens/s plus 10 ms initial latency.
        assert!(start.elapsed() >= Duration::from_millis(20));
        assert_eq!(server.stats().active_requests, 0);
    }

    #[test]
    fn seeded_disconnect_choices_repeat_and_vary_by_seed() {
        let choices = |seed| {
            (0..100)
                .map(|n| sample(seed, n, 2) < 0.4)
                .collect::<Vec<_>>()
        };
        assert_eq!(choices(5), choices(5));
        assert_ne!(choices(5), choices(6));
        assert!(choices(5).contains(&true));
        assert!(choices(5).contains(&false));
    }
}

#[cfg(test)]
mod amendment_tests {
    use super::*;
    use futures_util::StreamExt;

    fn http() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().build().unwrap()
    }

    #[tokio::test]
    async fn non_streaming_rate_uses_reported_tokens() {
        let server = MockServer::start(MockConfig {
            tokens_per_second: 10,
            default_answer: "one two three".into(),
            ..Default::default()
        })
        .await
        .unwrap();
        let start = std::time::Instant::now();
        let response: Value = http()
            .post(format!("{}/chat/completions", server.base_url()))
            .json(&json!({"messages":[]}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(response["usage"]["completion_tokens"], 3);
        assert!(start.elapsed() >= Duration::from_millis(300));
    }

    #[tokio::test]
    async fn accepts_up_to_32_mib_and_counts_extractor_rejections() {
        let server = MockServer::start(MockConfig::default()).await.unwrap();
        let url = format!("{}/chat/completions", server.base_url());
        let http = http();
        let response = http
            .post(&url)
            .json(&json!({"messages":[{"content":"x".repeat(3*1024*1024)}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let response = http
            .post(&url)
            .header("content-type", "application/json")
            .body("{".to_owned())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
        let response = http
            .post(&url)
            .header("content-type", "application/json")
            .body(" ".repeat(32 * 1024 * 1024 + 1))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 413);
        let stats = server.stats();
        assert_eq!(stats.requests_total, 3);
        assert_eq!(stats.by_status[&400], 1);
        assert_eq!(stats.by_status[&413], 1);
    }

    #[tokio::test]
    async fn aborted_latency_is_counted_as_499() {
        let server = MockServer::start(MockConfig {
            latency_ms: 10_000,
            ..Default::default()
        })
        .await
        .unwrap();
        let url = format!("{}/chat/completions", server.base_url());
        let request =
            tokio::spawn(
                async move { http().post(url).json(&json!({"messages":[]})).send().await },
            );
        tokio::time::timeout(Duration::from_secs(2), async {
            while server.stats().active_requests == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        request.abort();
        let _ = request.await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while server.stats().active_requests != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(server.stats().requests_total, 1);
        assert_eq!(server.stats().by_status.get(&499), Some(&1));
    }

    #[tokio::test]
    async fn injected_disconnect_is_transport_error() {
        let server = MockServer::start(MockConfig {
            faults: FaultConfig {
                disconnect_probability: 1.0,
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let response = http()
            .post(format!("{}/chat/completions", server.base_url()))
            .json(&json!({"stream":true,"messages":[]}))
            .send()
            .await
            .unwrap();
        let parts = response.bytes_stream().collect::<Vec<_>>().await;
        assert!(parts.iter().any(Result::is_err), "clean EOF: {parts:?}");
    }

    #[tokio::test]
    async fn route_status_is_per_model_and_last_entry_repeats() {
        assert!(
            MockServer::start(MockConfig {
                route_status: [("a".to_string(), vec![700])].into(),
                ..Default::default()
            })
            .await
            .is_err()
        );
        let server = MockServer::start(MockConfig {
            route_status: [("primary".to_string(), vec![429, 503])].into(),
            status_sequence: vec![500],
            ..Default::default()
        })
        .await
        .unwrap();
        let url = format!("{}/chat/completions", server.base_url());
        let mut seen = vec![];
        for model in ["primary", "primary", "primary", "backup", "backup"] {
            let response = http()
                .post(&url)
                .json(&json!({"model":model,"messages":[]}))
                .send()
                .await
                .unwrap();
            seen.push(response.status().as_u16());
        }
        // The global sequence still applies to models without an entry, by global ordinal.
        assert_eq!(seen, [429, 503, 503, 200, 200]);
        let stats = server.stats();
        assert_eq!(stats.by_model.get("primary"), Some(&3));
        assert_eq!(stats.by_model.get("backup"), Some(&2));
    }
}
