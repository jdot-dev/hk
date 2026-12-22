//! Pooled OpenAI-compatible Chat Completions client with bounded retries and SSE decoding.
mod gateway;
use futures_util::{Stream, StreamExt};
pub use gateway::{gateway_refusal, valid_gateway_ticket};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fmt,
    pin::Pin,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime},
};

/// Retry limits; max_attempts includes the initial request.
#[derive(Debug, Clone)]
pub struct RetryPolicy {
    /// Maximum HTTP attempts, clamped to at least one.
    pub max_attempts: u32,
    /// Initial exponential delay in milliseconds.
    pub base_ms: u64,
    /// Maximum backoff in milliseconds (Retry-After may exceed this).
    pub max_ms: u64,
    /// Largest Retry-After delay accepted before returning immediately.
    pub max_retry_after_ms: u64,
}
impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            base_ms: 100,
            max_ms: 2000,
            max_retry_after_ms: 30_000,
        }
    }
}
/// Client request deadlines and retry policy.
#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// Deadline per attempt, including response body consumption.
    pub timeout: Duration,
    /// Connection-establishment deadline per attempt.
    pub connect_timeout: Duration,
    /// Retry settings.
    pub retry: RetryPolicy,
    /// Honor proxy environment variables; disabled for local routers by default.
    pub use_system_proxy: bool,
    /// Model routes tried in order when the primary route fails with a fallback-eligible error.
    pub fallback_routes: Vec<String>,
}
impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            // HSK_LLM_TIMEOUT_SECS lets slow deep-reasoning routes (e.g. Opus planning) exceed 60s.
            timeout: Duration::from_secs(
                std::env::var("HSK_LLM_TIMEOUT_SECS")
                    .ok()
                    .and_then(|v| v.parse::<u64>().ok())
                    .filter(|&s| (1..=1800).contains(&s))
                    .unwrap_or(60),
            ),
            connect_timeout: Duration::from_secs(10),
            retry: RetryPolicy::default(),
            use_system_proxy: false,
            fallback_routes: Vec::new(),
        }
    }
}
/// A function invocation; arguments remain raw JSON text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "WireToolCall", into = "WireToolCall")]
pub struct ToolCall {
    /// Invocation identifier used by tool messages.
    pub id: String,
    /// Function name.
    pub name: String,
    /// Raw JSON argument string.
    pub arguments: String,
}
#[derive(Serialize, Deserialize)]
struct WireToolCall {
    id: String,
    #[serde(rename = "type", default = "function_type")]
    kind: String,
    function: WireFunction,
}
#[derive(Serialize, Deserialize)]
struct WireFunction {
    name: String,
    arguments: String,
}
fn function_type() -> String {
    "function".into()
}
impl From<WireToolCall> for ToolCall {
    fn from(t: WireToolCall) -> Self {
        Self {
            id: t.id,
            name: t.function.name,
            arguments: t.function.arguments,
        }
    }
}
impl From<ToolCall> for WireToolCall {
    fn from(t: ToolCall) -> Self {
        Self {
            id: t.id,
            kind: function_type(),
            function: WireFunction {
                name: t.name,
                arguments: t.arguments,
            },
        }
    }
}
/// A function offered to the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "WireToolDef", into = "WireToolDef")]
pub struct ToolDef {
    /// Function name.
    pub name: String,
    /// Model-facing description.
    pub description: String,
    /// JSON Schema for the arguments.
    pub parameters: Value,
}
#[derive(Serialize, Deserialize)]
struct WireToolDef {
    #[serde(rename = "type", default = "function_type")]
    kind: String,
    function: FunctionDef,
}
#[derive(Serialize, Deserialize)]
struct FunctionDef {
    name: String,
    description: String,
    parameters: Value,
}
impl From<WireToolDef> for ToolDef {
    fn from(t: WireToolDef) -> Self {
        Self {
            name: t.function.name,
            description: t.function.description,
            parameters: t.function.parameters,
        }
    }
}
impl From<ToolDef> for WireToolDef {
    fn from(t: ToolDef) -> Self {
        Self {
            kind: function_type(),
            function: FunctionDef {
                name: t.name,
                description: t.description,
                parameters: t.parameters,
            },
        }
    }
}
/// A conversation message serialized using OpenAI role names.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Message {
    /// System instructions.
    System {
        /// Instructions.
        content: String,
    },
    /// User input.
    User {
        /// Input text.
        content: String,
    },
    /// Assistant text and/or function invocations; null content is valid.
    Assistant {
        /// Optional assistant text.
        content: Option<String>,
        /// Function calls.
        #[serde(
            default,
            deserialize_with = "null_default",
            skip_serializing_if = "Vec::is_empty"
        )]
        tool_calls: Vec<ToolCall>,
    },
    /// Result of a function invocation.
    Tool {
        /// Corresponding invocation identifier.
        tool_call_id: String,
        /// Tool output.
        content: String,
    },
}
/// Chat Completions input, shared by streaming and non-streaming calls.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatRequest {
    /// Model routing name.
    pub model: String,
    /// Conversation history.
    pub messages: Vec<Message>,
    /// Available functions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolDef>,
    /// Optional sampling temperature.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// Optional completion token limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
}
/// Token usage as reported by the server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageWire {
    /// Input tokens.
    pub prompt_tokens: u64,
    /// Output tokens.
    pub completion_tokens: u64,
    /// Total tokens.
    pub total_tokens: u64,
}
/// A completed non-streaming response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatResponse {
    /// Top-level model reported by the server, when supplied.
    #[serde(default)]
    pub model: Option<String>,
    /// Assistant message.
    pub message: Message,
    /// Server finish reason.
    pub finish_reason: String,
    /// Optional server usage counters.
    pub usage: Option<UsageWire>,
    /// Prompt tokens reused from cache, already included in prompt_tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
    /// Reasoning tokens, already included in completion_tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    /// Server-reported prefill time in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_ms: Option<f64>,
    /// Server-reported decode time in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode_ms: Option<f64>,
    /// Fallback route that served this response; `None` when the primary route answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_route: Option<String>,
    /// Routes that failed (after their retry budget) before this response was obtained, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failovers: Vec<Failover>,
}
impl ChatResponse {
    /// Whether a fallback route, rather than the requested model route, produced this response.
    pub fn used_fallback(&self) -> bool {
        self.fallback_route.is_some()
    }
}
/// Record of one route that failed before the client moved on to the next fallback route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failover {
    /// Model route that failed.
    pub route: String,
    /// Credential-safe error text for that route's final attempt.
    pub error: String,
}
/// A route and the typed error that ended its retry budget.
#[derive(Debug)]
pub struct RouteFailure {
    /// Model route that failed.
    pub route: String,
    /// Final error for that route.
    pub error: LlmError,
}
impl From<&RouteFailure> for Failover {
    fn from(f: &RouteFailure) -> Self {
        Self {
            route: f.route.clone(),
            error: f.error.to_string(),
        }
    }
}
/// Incremental content; concatenate function fields by index to assemble calls.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    /// A fragment of assistant text.
    TextDelta(String),
    /// A function fragment, possibly containing only argument text.
    ToolCallDelta {
        /// Zero-based function-call index.
        index: usize,
        /// Optional identifier fragment.
        id: Option<String>,
        /// Optional function-name fragment.
        name: Option<String>,
        /// Raw argument fragment.
        arguments_delta: String,
    },
    /// Emitted only after [DONE], with usage collected from any preceding chunk.
    Done {
        /// Final server finish reason.
        finish_reason: String,
        /// Optional usage.
        usage: Option<UsageWire>,
    },
}
/// Typed transport, protocol, and cancellation errors, with credential-safe messages.
#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    /// Non-success HTTP status with a bounded, redacted response snippet.
    #[error("HTTP {status}: {body_snippet}")]
    Http {
        /// HTTP code.
        status: u16,
        /// Redacted body prefix.
        body_snippet: String,
    },
    /// HTTP 429 after exhausting retries.
    #[error("rate limited (retry after {retry_after_ms:?} ms)")]
    RateLimited {
        /// Parsed Retry-After delay.
        retry_after_ms: Option<u64>,
    },
    /// A trusted loopback gateway confirmed the request stopped before its debit.
    #[error("gateway refused before dispatch ({code})")]
    GatewayRefused {
        /// Allowlisted v1 reason. Never contains a provider message.
        code: &'static str,
        /// Delay for a temporary refusal. Only the scheduler may retry.
        retry_after_ms: Option<u64>,
    },
    /// Request or body deadline expired.
    #[error("request timed out")]
    Timeout,
    /// Connection or transport error without sensitive request details.
    #[error("connection error: {0}")]
    Connect(String),
    /// Invalid request configuration, without sensitive values.
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    /// Invalid protocol data without echoing server content.
    #[error("decode error: {0}")]
    Decode(String),
    /// Stream ended before [DONE].
    #[error("stream closed before completion")]
    StreamClosed,
    /// Explicit cancellation by an enclosing operation.
    #[error("request cancelled")]
    Cancelled,
    /// The primary route and every attempted fallback route failed; failures are in attempt order.
    #[error("all routes failed: {}", summarize(failures))]
    RoutesExhausted {
        /// One entry per attempted route; never empty.
        failures: Vec<RouteFailure>,
    },
}
fn summarize(failures: &[RouteFailure]) -> String {
    failures
        .iter()
        .map(|f| format!("{}: {}", f.route, f.error))
        .collect::<Vec<_>>()
        .join("; ")
}
impl LlmError {
    /// Whether retrying a fresh request may succeed (streams are never retried).
    pub fn is_retryable(&self) -> bool {
        if let Self::RoutesExhausted { .. } = self {
            return self.last_error().is_retryable();
        }
        self.is_fallback_eligible()
    }
    /// Whether this error, after the route's retry budget, should move the request to a fallback route.
    pub fn is_fallback_eligible(&self) -> bool {
        matches!(
            self,
            Self::Timeout
                | Self::Connect(_)
                | Self::RateLimited { .. }
                | Self::Http {
                    status: 500 | 502 | 503 | 504,
                    ..
                }
        )
    }
    /// The error of the last attempted route for `RoutesExhausted`, otherwise `self`.
    pub fn last_error(&self) -> &LlmError {
        match self {
            Self::RoutesExhausted { failures } => {
                failures.last().map_or(self, |f| f.error.last_error())
            }
            other => other,
        }
    }
    /// Retry-After delay carried by the (last) rate-limit error, if any.
    pub fn retry_after_ms(&self) -> Option<u64> {
        match self.last_error() {
            Self::RateLimited { retry_after_ms } => *retry_after_ms,
            _ => None,
        }
    }
}
/// Shared HTTP pool; clones reuse connections and never reveal credentials in Debug.
#[derive(Clone)]
pub struct ChatClient {
    url: String,
    key: Option<String>,
    http: reqwest::Client,
    retry: RetryPolicy,
    fallback_routes: Vec<String>,
    zero_price_model: Option<String>,
    gateway_ticket: Option<String>,
}
impl fmt::Debug for ChatClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChatClient")
            .field("credentials", &"[REDACTED]")
            .field("retry", &self.retry)
            .field("fallback_routes", &self.fallback_routes)
            .finish_non_exhaustive()
    }
}
/// Owned, sendable stream of incremental chat events.
pub type ChatStream = Pin<Box<dyn Stream<Item = Result<StreamEvent, LlmError>> + Send>>;
impl ChatClient {
    /// Pin one non-streaming, tool-free request to a zero-price route on a trusted gateway.
    /// A gateway must independently enforce the spending limit before forwarding.
    pub fn new_zero_price(
        base_url: &str,
        api_key: Option<String>,
        model: &str,
        mut cfg: ClientConfig,
    ) -> Result<Self, LlmError> {
        validate_model(model)?;
        cfg.use_system_proxy = false;
        cfg.retry.max_attempts = 1;
        cfg.fallback_routes.clear();
        let mut client = Self::new(base_url, api_key, cfg)?;
        client.zero_price_model = Some(model.to_owned());
        Ok(client)
    }

    /// Create a client using rustls and a reusable connection pool.
    pub fn new(
        base_url: &str,
        api_key: Option<String>,
        cfg: ClientConfig,
    ) -> Result<Self, LlmError> {
        let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
        let parsed = reqwest::Url::parse(&url)
            .map_err(|_| LlmError::InvalidRequest("invalid base URL".into()))?;
        if !matches!(parsed.scheme(), "http" | "https")
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err(LlmError::InvalidRequest("unsupported base URL".into()));
        }
        let mut builder = reqwest::Client::builder()
            .timeout(cfg.timeout)
            .connect_timeout(cfg.connect_timeout)
            .redirect(reqwest::redirect::Policy::none());
        if cfg.retry.max_attempts <= 1 {
            // A caller doing per-request accounting must also own transport retries.
            builder = builder.retry(reqwest::retry::never());
        }
        if !cfg.use_system_proxy {
            builder = builder.no_proxy();
        }
        let mut fallback_routes = Vec::with_capacity(cfg.fallback_routes.len());
        for route in &cfg.fallback_routes {
            validate_model(route)?;
            let route = route.trim().to_owned();
            if !fallback_routes.contains(&route) {
                fallback_routes.push(route);
            }
        }
        let http = builder
            .build()
            .map_err(|_| LlmError::Connect("client initialization failed".into()))?;
        Ok(Self {
            url,
            key: api_key,
            http,
            retry: cfg.retry,
            fallback_routes,
            zero_price_model: None,
            gateway_ticket: None,
        })
    }
    /// Fallback model routes configured for `chat` and `chat_with_timeout`, in order.
    pub fn fallback_routes(&self) -> &[String] {
        &self.fallback_routes
    }
    /// Execute a non-streaming request, retrying eligible failures, then trying configured fallbacks.
    pub async fn chat(&self, req: &ChatRequest) -> Result<ChatResponse, LlmError> {
        self.chat_routes(req, &self.fallback_routes, None, None)
            .await
    }
    /// Execute with a per-attempt timeout overriding the client default, with configured fallbacks.
    pub async fn chat_with_timeout(
        &self,
        req: &ChatRequest,
        timeout: Duration,
    ) -> Result<ChatResponse, LlmError> {
        self.chat_routes(req, &self.fallback_routes, Some(timeout), None)
            .await
    }
    /// Execute with an explicit fallback route list that replaces the configured one for this call.
    pub async fn chat_with_fallbacks(
        &self,
        req: &ChatRequest,
        fallback_routes: &[String],
        timeout: Option<Duration>,
    ) -> Result<ChatResponse, LlmError> {
        self.chat_routes(req, fallback_routes, timeout, None).await
    }
    /// Execute with an explicit fallback list under one overall deadline for the whole chain.
    ///
    /// The time left is divided across the routes not yet tried: each route (with its retries)
    /// gets `remaining / routes_left`, so a chain never multiplies the caller's timeout and a
    /// route that fails early leaves its unused share to the later ones. A route that uses up its
    /// share fails with [`LlmError::Timeout`] and the next route is tried.
    pub async fn chat_with_deadline(
        &self,
        req: &ChatRequest,
        fallback_routes: &[String],
        deadline: std::time::Instant,
    ) -> Result<ChatResponse, LlmError> {
        let deadline = tokio::time::Instant::from_std(deadline);
        self.chat_routes(req, fallback_routes, None, Some(deadline))
            .await
    }
    /// One route with its retry budget, bounded by its share of the overall deadline when set.
    async fn chat_share(
        &self,
        req: &ChatRequest,
        timeout: Option<Duration>,
        deadline: Option<tokio::time::Instant>,
        routes_left: usize,
    ) -> Result<ChatResponse, LlmError> {
        let Some(deadline) = deadline else {
            return self.chat_inner(req, timeout).await;
        };
        let share = deadline.saturating_duration_since(tokio::time::Instant::now())
            / u32::try_from(routes_left.max(1)).unwrap_or(u32::MAX);
        if share.is_zero() {
            return Err(LlmError::Timeout);
        }
        tokio::time::timeout(share, self.chat_inner(req, Some(share)))
            .await
            .unwrap_or(Err(LlmError::Timeout))
    }
    async fn chat_routes(
        &self,
        req: &ChatRequest,
        fallback_routes: &[String],
        timeout: Option<Duration>,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<ChatResponse, LlmError> {
        let primary = req.model.trim();
        if self.zero_price_model.is_some() && !fallback_routes.is_empty() {
            return Err(LlmError::InvalidRequest(
                "zero-price route forbids fallbacks".into(),
            ));
        }
        let mut routes: Vec<&str> = Vec::new();
        for route in fallback_routes.iter().map(|r| r.trim()) {
            if !route.is_empty() && route != primary && !routes.contains(&route) {
                routes.push(route);
            }
        }
        let error = match self
            .chat_share(req, timeout, deadline, routes.len() + 1)
            .await
        {
            Ok(response) => return Ok(response),
            Err(error) => error,
        };
        if routes.is_empty() || !error.is_fallback_eligible() {
            return Err(error);
        }
        let mut failures = vec![RouteFailure {
            route: req.model.clone(),
            error,
        }];
        let mut fallback_req = req.clone();
        for (index, route) in routes.iter().copied().enumerate() {
            fallback_req.model = route.to_owned();
            match self
                .chat_share(&fallback_req, timeout, deadline, routes.len() - index)
                .await
            {
                Ok(mut response) => {
                    response.fallback_route = Some(route.to_owned());
                    response.failovers = failures.iter().map(Failover::from).collect();
                    return Ok(response);
                }
                Err(error) => {
                    let eligible = error.is_fallback_eligible();
                    failures.push(RouteFailure {
                        route: route.to_owned(),
                        error,
                    });
                    // A non-eligible error (bad request, decode, cancel) would recur on later routes.
                    if !eligible {
                        break;
                    }
                }
            }
        }
        Err(LlmError::RoutesExhausted { failures })
    }
    async fn chat_inner(
        &self,
        req: &ChatRequest,
        timeout: Option<Duration>,
    ) -> Result<ChatResponse, LlmError> {
        for attempt in 0..self.retry.max_attempts.max(1) {
            let result = async {
                let mut response = self.send(req, false, timeout).await?;
                let bytes = if let Some(model) = &self.zero_price_model {
                    let mut bytes = Vec::new();
                    while let Some(chunk) = response.chunk().await.map_err(transport)? {
                        if bytes.len().saturating_add(chunk.len()) > 4 * 1024 * 1024 {
                            return Err(LlmError::Decode("oversized zero-price response".into()));
                        }
                        bytes.extend_from_slice(&chunk);
                    }
                    let data: Value = serde_json::from_slice(&bytes).map_err(|_| decode())?;
                    if data["model"].as_str() != Some(model)
                        || !is_zero_price(&data["usage"]["cost"])
                        || data.get("cost").is_some_and(|v| !is_zero_price(v))
                        || data["usage"]
                            .get("is_byok")
                            .is_some_and(|v| v.as_bool() != Some(false))
                        || data["usage"].get("cost_details").is_some_and(|v| {
                            !v.as_object().is_some_and(|m| m.values().all(is_zero_price))
                        })
                    {
                        return Err(LlmError::Decode(
                            "unverified zero-price response or model".into(),
                        ));
                    }
                    bytes.into()
                } else {
                    response.bytes().await.map_err(transport)?
                };
                #[derive(Deserialize)]
                struct Envelope {
                    model: Option<String>,
                    choices: Vec<Choice>,
                    usage: Option<DetailedUsage>,
                    #[serde(default)]
                    timings: Value,
                }
                // Optional vendor extensions must never make a valid answer undecodable.
                #[derive(Deserialize)]
                struct DetailedUsage {
                    #[serde(flatten)]
                    counts: UsageWire,
                    #[serde(default)]
                    prompt_tokens_details: Value,
                    #[serde(default)]
                    completion_tokens_details: Value,
                }
                #[derive(Deserialize)]
                struct Choice {
                    message: Message,
                    #[serde(default = "stop", deserialize_with = "null_stop")]
                    finish_reason: String,
                }
                let body: Envelope = serde_json::from_slice(&bytes).map_err(|_| decode())?;
                let choice = body.choices.into_iter().next().ok_or_else(decode)?;
                let cached_tokens = body.usage.as_ref().and_then(|u| {
                    u.prompt_tokens_details["cached_tokens"]
                        .as_u64()
                        .filter(|n| *n <= u.counts.prompt_tokens)
                });
                let reasoning_tokens = body.usage.as_ref().and_then(|u| {
                    u.completion_tokens_details["reasoning_tokens"]
                        .as_u64()
                        .filter(|n| *n <= u.counts.completion_tokens)
                });
                let millis = |key: &str| body.timings[key].as_f64().filter(|n| *n >= 0.0);
                Ok(ChatResponse {
                    model: body.model,
                    message: choice.message,
                    finish_reason: choice.finish_reason,
                    usage: body.usage.map(|u| u.counts),
                    cached_tokens,
                    reasoning_tokens,
                    prompt_ms: millis("prompt_ms"),
                    decode_ms: millis("predicted_ms"),
                    fallback_route: None,
                    failovers: Vec::new(),
                })
            }
            .await;
            match result {
                Ok(r) => return Ok(r),
                Err(e) => {
                    if !self.wait_retry(&e, attempt).await {
                        return Err(e);
                    }
                }
            }
        }
        Err(LlmError::Cancelled)
    }
    /// Open an SSE response; once headers succeed, no retry is attempted.
    pub async fn chat_stream(&self, req: &ChatRequest) -> Result<ChatStream, LlmError> {
        for attempt in 0..self.retry.max_attempts.max(1) {
            match self.send(req, true, None).await {
                Ok(response) => {
                    return Ok(parse_stream(
                        response
                            .bytes_stream()
                            .map(|r| r.map(|b| b.to_vec()).map_err(transport)),
                    ));
                }
                Err(e) => {
                    if !self.wait_retry(&e, attempt).await {
                        return Err(e);
                    }
                }
            }
        }
        Err(LlmError::Cancelled)
    }
    async fn send(
        &self,
        req: &ChatRequest,
        stream: bool,
        timeout: Option<Duration>,
    ) -> Result<reqwest::Response, LlmError> {
        validate_model(&req.model)?;
        let mut body = serde_json::to_value(req).map_err(|_| decode())?;
        body["stream"] = json!(stream);
        if let Some(model) = &self.zero_price_model {
            if stream
                || model != &req.model
                || !req.tools.is_empty()
                || req.max_tokens.unwrap_or(0) == 0
            {
                return Err(LlmError::InvalidRequest(
                    "zero-price route requires a pinned, bounded, tool-free chat".into(),
                ));
            }
            body["provider"] = json!({
                "allow_fallbacks": false,
                "max_price": {"prompt":0, "completion":0, "request":0}
            });
            body["usage"] = json!({"include":true});
        }
        if stream {
            body["stream_options"] = json!({"include_usage":true});
        }
        let mut request = self.http.post(&self.url).json(&body);
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        if let Some(key) = &self.key {
            request = request.bearer_auth(key);
        }
        if let Some(ticket) = &self.gateway_ticket {
            request = request.header("x-hk-ticket", ticket);
        }
        let response = request.send().await.map_err(transport)?;
        if let Some(ticket) = &self.gateway_ticket {
            return gateway::verify(response, ticket).await;
        }
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status().as_u16();
        let retry_after_ms = retry_after(
            response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
        );
        if status == 429 || (status == 503 && retry_after_ms.is_some()) {
            return Err(LlmError::RateLimited { retry_after_ms });
        }
        // Bound error-body reads; authenticated error bodies are never exposed.
        let mut bytes = Vec::new();
        let mut chunks = response.bytes_stream();
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk.map_err(transport)?;
            bytes.extend_from_slice(&chunk);
            if bytes.len() >= 8192 {
                break;
            }
        }
        let mut snippet = String::from_utf8_lossy(&bytes).into_owned();
        if self.key.as_ref().is_some_and(|key| !key.is_empty()) {
            // Omit the body entirely: even partial, encoded, or transformed echoes are secret-safe.
            snippet = "[response body omitted for authenticated request]".into();
        }
        Err(LlmError::Http {
            status,
            body_snippet: snippet.chars().take(512).collect(),
        })
    }
    async fn wait_retry(&self, error: &LlmError, attempt: u32) -> bool {
        if !error.is_retryable() || attempt + 1 >= self.retry.max_attempts.max(1) {
            return false;
        }
        if matches!(error, LlmError::RateLimited { retry_after_ms: Some(ms) } if *ms > self.retry.max_retry_after_ms)
        {
            return false;
        }
        let exp = self
            .retry
            .base_ms
            .saturating_mul(1u64.checked_shl(attempt).unwrap_or(u64::MAX))
            .min(self.retry.max_ms);
        static SEQUENCE: AtomicU64 = AtomicU64::new(1);
        let nonce = SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ^ SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .subsec_nanos() as u64;
        let delay = exp / 2 + nonce.wrapping_mul(6364136223846793005) % (exp - exp / 2 + 1);
        let delay = match error {
            LlmError::RateLimited {
                retry_after_ms: Some(ms),
            } => delay.max(*ms),
            _ => delay,
        };
        tokio::time::sleep(Duration::from_millis(delay)).await;
        true
    }
}
fn validate_model(model: &str) -> Result<(), LlmError> {
    if model.trim().is_empty()
        || matches!(
            model.trim().to_ascii_lowercase().as_str(),
            "free" | "local" | "paid" | "unknown"
        )
    {
        return Err(LlmError::InvalidRequest(
            "model must be an exact ID, not a cost class".into(),
        ));
    }
    Ok(())
}
fn transport(e: reqwest::Error) -> LlmError {
    if e.is_builder() {
        LlmError::InvalidRequest("invalid request configuration".into())
    } else if e.is_connect() {
        LlmError::Connect("connection establishment failed".into())
    } else if e.is_timeout() {
        LlmError::Timeout
    } else {
        LlmError::Connect("HTTP transport failed".into())
    }
}
fn null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}
fn stop() -> String {
    "stop".into()
}
fn null_stop<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_else(stop))
}
fn decode() -> LlmError {
    LlmError::Decode("invalid chat response".into())
}
/// Accept only explicit numeric zero or decimal zero strings in provider price fields.
pub fn is_zero_price(value: &Value) -> bool {
    match value {
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::String(s) => {
            s == "0"
                || s.strip_prefix("0.").is_some_and(|fraction| {
                    !fraction.is_empty() && fraction.bytes().all(|b| b == b'0')
                })
        }
        _ => false,
    }
}

fn retry_after(value: Option<&str>) -> Option<u64> {
    let value = value?;
    if let Ok(seconds) = value.trim().parse::<u64>() {
        return Some(seconds.saturating_mul(1000));
    }
    let until = httpdate::parse_http_date(value).ok()?;
    Some(
        until
            .duration_since(SystemTime::now())
            .unwrap_or_default()
            .as_millis()
            .min(u64::MAX as u128) as u64,
    )
}
#[derive(Default)]
struct Sse {
    pending: Vec<u8>,
    data: Vec<String>,
}
impl Sse {
    fn push(&mut self, bytes: &[u8]) -> Result<Vec<String>, LlmError> {
        self.pending.extend_from_slice(bytes);
        let mut events = vec![];
        while let Some(end) = self.pending.iter().position(|b| *b == b'\n') {
            let mut line = self.pending.drain(..=end).collect::<Vec<_>>();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            let line = std::str::from_utf8(&line).map_err(|_| decode())?;
            if line.is_empty() {
                if !self.data.is_empty() {
                    events.push(self.data.join("\n"));
                    self.data.clear();
                }
            } else if let Some(data) = line.strip_prefix("data:") {
                self.data
                    .push(data.strip_prefix(' ').unwrap_or(data).to_owned());
            }
        }
        if self.pending.len() > 8 * 1024 * 1024
            || self.data.iter().map(String::len).sum::<usize>() > 8 * 1024 * 1024
        {
            return Err(decode());
        }
        Ok(events)
    }
}
#[derive(Deserialize)]
struct Chunk {
    #[serde(default)]
    choices: Vec<ChunkChoice>,
    usage: Option<UsageWire>,
}
#[derive(Deserialize)]
struct ChunkChoice {
    #[serde(default)]
    index: usize,
    #[serde(default, deserialize_with = "null_default")]
    delta: Delta,
    finish_reason: Option<String>,
}
#[derive(Default, Deserialize)]
struct Delta {
    content: Option<String>,
    #[serde(default, deserialize_with = "null_default")]
    tool_calls: Vec<CallDelta>,
}
#[derive(Deserialize)]
struct CallDelta {
    #[serde(default, deserialize_with = "null_default")]
    index: usize,
    id: Option<String>,
    #[serde(default)]
    function: FunctionDelta,
}
#[derive(Default, Deserialize)]
struct FunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}
fn parse_stream<S>(source: S) -> ChatStream
where
    S: Stream<Item = Result<Vec<u8>, LlmError>> + Send + 'static,
{
    Box::pin(async_stream::try_stream! {
        futures_util::pin_mut!(source);
        let mut sse=Sse::default(); let mut finish=None; let mut usage=None;
        while let Some(bytes)=source.next().await {
            for event in sse.push(&bytes?)? {
                if event.trim()=="[DONE]" { yield StreamEvent::Done { finish_reason:finish.unwrap_or_else(||"stop".into()),usage }; return; }
                let chunk:Chunk=serde_json::from_str(&event).map_err(|_|decode())?;
                if chunk.usage.is_some() { usage=chunk.usage; }
                for choice in chunk.choices.into_iter().filter(|c|c.index==0) {
                    if choice.finish_reason.is_some() { finish=choice.finish_reason; }
                    if let Some(text)=choice.delta.content { yield StreamEvent::TextDelta(text); }
                    for call in choice.delta.tool_calls { yield StreamEvent::ToolCallDelta { index:call.index,id:call.id,name:call.function.name,arguments_delta:call.function.arguments.unwrap_or_default() }; }
                }
            }
        }
        // EOF may terminate the final data line without a blank SSE separator.
        if sse.push(b"\n\n")?.iter().any(|event| event.trim() == "[DONE]") {
            yield StreamEvent::Done { finish_reason: finish.unwrap_or_else(stop), usage };
            return;
        }
        Err(LlmError::StreamClosed)?;
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn price_fields_require_an_explicit_zero() {
        for v in [json!(0), json!(0.0), json!("0"), json!("0.0000")] {
            assert!(is_zero_price(&v));
        }
        for v in [
            json!(null),
            json!(false),
            json!({}),
            json!(-1),
            json!(0.000001),
            json!("0."),
            json!("0e9"),
            json!(""),
            json!(" 0"),
        ] {
            assert!(!is_zero_price(&v));
        }
    }

    #[tokio::test]
    async fn pinned_clients_reject_overrides_and_unbounded_requests_before_connecting() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let id = "openrouter/test/fixture:free";
        let cfg = ClientConfig {
            fallback_routes: vec!["forbidden".to_owned()],
            timeout: Duration::from_millis(50),
            ..Default::default()
        };
        let client = ChatClient::new_zero_price(
            &format!("http://{}/v1", listener.local_addr().unwrap()),
            None,
            id,
            cfg,
        )
        .unwrap();
        assert!(client.fallback_routes().is_empty());
        assert_eq!(client.retry.max_attempts, 1);
        let mut req = ChatRequest {
            model: id.into(),
            messages: vec![],
            tools: vec![],
            max_tokens: Some(64),
            temperature: None,
        };
        assert!(matches!(
            client.chat_stream(&req).await,
            Err(LlmError::InvalidRequest(_))
        ));
        assert!(matches!(
            client
                .chat_with_fallbacks(&req, &["bad".into()], None)
                .await,
            Err(LlmError::InvalidRequest(_))
        ));
        req.model = "wrong".into();
        assert!(matches!(
            client.chat(&req).await,
            Err(LlmError::InvalidRequest(_))
        ));
        req.model = id.into();
        for limit in [None, Some(0)] {
            req.max_tokens = limit;
            assert!(matches!(
                client.chat(&req).await,
                Err(LlmError::InvalidRequest(_))
            ));
        }
    }
    #[tokio::test]
    async fn every_byte_boundary_and_multiline_sse() {
        let wire=": comment\r\ndata: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hé🙂\"},\n data ignored\ndata: \"finish_reason\":null}]}\r\n\r\ndata: [DONE]\r\n\r\n".as_bytes();
        for split in 0..=wire.len() {
            let parts = vec![Ok(wire[..split].to_vec()), Ok(wire[split..].to_vec())];
            let events = parse_stream(futures_util::stream::iter(parts))
                .collect::<Vec<_>>()
                .await;
            assert_eq!(events.len(), 2, "split {split}: {events:?}");
            assert_eq!(
                events[0].as_ref().unwrap(),
                &StreamEvent::TextDelta("hé🙂".into())
            );
            assert!(matches!(
                events[1],
                Ok(StreamEvent::Done { usage: None, .. })
            ));
        }
        let events = parse_stream(futures_util::stream::iter(
            wire.iter().map(|b| Ok(vec![*b])).collect::<Vec<_>>(),
        ))
        .collect::<Vec<_>>()
        .await;
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(Result::is_ok));
    }
    #[tokio::test]
    async fn usage_on_finish_chunk_and_eof_without_done() {
        let finish = b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":3,\"total_tokens\":5}}\n\n";
        let events = parse_stream(futures_util::stream::iter(vec![
            Ok(finish.to_vec()),
            Ok(b"data: [DONE]\n\n".to_vec()),
        ]))
        .collect::<Vec<_>>()
        .await;
        assert!(
            matches!(&events[0], Ok(StreamEvent::Done { finish_reason, usage: Some(UsageWire { total_tokens:5,.. }) }) if finish_reason == "length")
        );
        let events = parse_stream(futures_util::stream::iter(vec![Ok(finish.to_vec())]))
            .collect::<Vec<_>>()
            .await;
        assert!(matches!(events.as_slice(), [Err(LlmError::StreamClosed)]));
    }
    #[test]
    fn retry_after_supports_seconds_and_http_dates() {
        assert_eq!(retry_after(Some("2")), Some(2000));
        let date = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(10));
        assert!((8000..=10000).contains(&retry_after(Some(&date)).unwrap()));
        assert_eq!(retry_after(Some("invalid")), None);
    }
    #[test]
    fn timeout_env_config_behavior() {
        unsafe {
            std::env::remove_var("HSK_LLM_TIMEOUT_SECS");
            assert_eq!(ClientConfig::default().timeout, Duration::from_secs(60));

            std::env::set_var("HSK_LLM_TIMEOUT_SECS", "300");
            assert_eq!(ClientConfig::default().timeout, Duration::from_secs(300));

            std::env::set_var("HSK_LLM_TIMEOUT_SECS", "9999");
            assert_eq!(ClientConfig::default().timeout, Duration::from_secs(60));

            std::env::set_var("HSK_LLM_TIMEOUT_SECS", "0");
            assert_eq!(ClientConfig::default().timeout, Duration::from_secs(60));

            std::env::set_var("HSK_LLM_TIMEOUT_SECS", "invalid");
            assert_eq!(ClientConfig::default().timeout, Duration::from_secs(60));

            std::env::remove_var("HSK_LLM_TIMEOUT_SECS");
        }
    }
}
