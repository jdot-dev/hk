//! Router model catalog, cost classification and allocation-free matching.
use crate::{HttpGet, SourceError, SourceSnapshot, SourcesConfig};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

/// Conservative cost classification for route confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cost {
    /// Route advertises free usage or all published prices are zero.
    Free,
    /// Route is explicitly local.
    Local,
    /// At least one published price is positive.
    Paid,
    /// Insufficient pricing evidence.
    Unknown,
}
/// Searchable model route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Route {
    /// Advertised output modalities; absent catalogs retain legacy chat support.
    #[serde(default)]
    pub output_modalities: Option<Vec<String>>,
    /// Full model ID.
    pub id: String,
    /// Text before the first slash, or alias.
    pub group: String,
    /// Advertised context length when present.
    pub context_length: Option<u64>,
    /// Endpoint that advertised this exact ID.
    pub base_url: String,
    /// Credential variable name for this endpoint.
    pub api_key_env: Option<String>,
    /// Cost category; never silently selects a paid route.
    pub cost: Cost,
}
/// Classify published prices first, then explicit free and local evidence.
pub fn classify_cost(id: &str, pricing: &Value) -> Cost {
    if let Some(prices) = pricing.as_object().filter(|m| !m.is_empty()) {
        let nums: Vec<_> = prices
            .values()
            .map(|v| {
                v.as_f64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
                    .filter(|n| n.is_finite())
            })
            .collect();
        if nums.iter().all(|n| *n == Some(0.0)) {
            return Cost::Free;
        }
        if nums.iter().any(|n| n.is_some_and(|n| n > 0.0)) {
            return Cost::Paid;
        }
    }
    if (pricing.is_null() || pricing.as_object().is_some_and(|p| p.is_empty()))
        && id.ends_with(":free")
    {
        return Cost::Free;
    }
    let group = id.split_once('/').map(|(g, _)| g).unwrap_or("alias");
    if matches!(group, "llamacpp" | "llama-cpp") {
        return Cost::Local;
    }
    Cost::Unknown
}
/// Model-request purpose, shared by interactive and headless callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestAction {
    /// Generate a worker prompt.
    Prompt,
    /// Plan a DAG, including its one repair round.
    Plan,
    /// Probe a route; approval is never remembered.
    Probe,
    /// Dispatch workers.
    Dispatch,
}
impl RequestAction {
    /// Action label for a destination confirmation.
    pub fn label(self) -> &'static str {
        match self {
            Self::Prompt => "Generate prompt",
            Self::Plan => "Plan DAG (including repair)",
            Self::Probe => "Probe",
            Self::Dispatch => "Dispatch",
        }
    }
}
/// Decision from the single request gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    /// The request may proceed.
    Proceed,
    /// The same action is already running for this exact ID.
    Ignore,
    /// Explicit approval is required; includes the exact destination and action.
    Confirm(String),
}
/// Authorize every model action using its fresh cost and explicit or session approval.
pub fn request_gate(
    action: RequestAction,
    id: &str,
    cost: Cost,
    approved: bool,
    in_flight: bool,
) -> Gate {
    if in_flight {
        return Gate::Ignore;
    }
    if !approved && matches!(cost, Cost::Paid | Cost::Unknown) {
        Gate::Confirm(format!(
            "{}: route {id:?} [{}]\nrequires typed yes (--yes-paid)",
            action.label(),
            match cost {
                Cost::Paid => "paid",
                _ => "unknown",
            }
        ))
    } else {
        Gate::Proceed
    }
}

/// Lower-case cost class shown in confirmations and headless output.
pub fn cost_label(cost: Cost) -> &'static str {
    match cost {
        Cost::Free => "free",
        Cost::Local => "local",
        Cost::Paid => "paid",
        Cost::Unknown => "unknown",
    }
}
/// Every route of a chain in attempt order with its cost class, one numbered line each.
pub fn chain_lines(chain: &[(&str, Cost)]) -> String {
    chain
        .iter()
        .enumerate()
        .map(|(i, (id, cost))| {
            format!(
                "{}. {} {id:?} [{}]",
                i + 1,
                if i == 0 { "primary" } else { "fallback" },
                cost_label(*cost)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}
/// Gate a primary route together with its fallbacks: every paid or unknown-cost entry anywhere
/// in the chain needs its own approval, exactly as if it were the primary route.
///
/// `approved` is asked per exact ID, so an approval remembered for one entry never covers another.
/// A one-entry chain gives the same decision and text as [`request_gate`].
pub fn request_chain_gate(
    action: RequestAction,
    chain: &[(&str, Cost)],
    approved: &dyn Fn(&str) -> bool,
    in_flight: bool,
) -> Gate {
    if let [(id, cost)] = chain {
        return request_gate(action, id, *cost, approved(id), in_flight);
    }
    if in_flight {
        return Gate::Ignore;
    }
    let pending: Vec<String> = chain
        .iter()
        .filter(|(id, cost)| matches!(cost, Cost::Paid | Cost::Unknown) && !approved(id))
        .map(|(id, cost)| format!("{id:?} [{}]", cost_label(*cost)))
        .collect();
    if pending.is_empty() {
        Gate::Proceed
    } else {
        Gate::Confirm(format!(
            "{}: route chain, tried in this order\n{}\n{} requires typed yes (--yes-paid)",
            action.label(),
            chain_lines(chain),
            pending.join(", ")
        ))
    }
}

/// Route matching semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterMode {
    /// Case-sensitive ID prefix.
    Prefix,
    /// Case-sensitive substring anywhere in the ID.
    Substring,
}
/// Return borrowed routes matching an ID prefix or substring; no per-route allocation.
pub fn filter<'a>(routes: &'a [Route], query: &str, mode: FilterMode) -> Vec<&'a Route> {
    routes
        .iter()
        .filter(|r| r.supports_text())
        .filter(|r| match mode {
            FilterMode::Prefix => r.id.starts_with(query),
            FilterMode::Substring => r.id.contains(query),
        })
        .collect()
}
/// Return configured pins in configuration order, omitting unknown IDs and duplicates.
pub fn pinned<'a>(routes: &'a [Route], ids: &[String]) -> Vec<&'a Route> {
    let mut found = vec![];
    for id in ids {
        if !found.iter().any(|r: &&Route| r.id == *id)
            && let Some(r) = routes.iter().find(|r| r.id == *id && r.supports_text())
        {
            found.push(r);
        }
    }
    found
}
/// Cached model list, preserving previous routes on HTTP or payload failure.
#[derive(Debug, Default)]
pub struct RoutesReader {
    snapshot: SourceSnapshot<Route>,
}
impl RoutesReader {
    /// Last successful route list.
    pub fn items(&self) -> &[Route] {
        &self.snapshot.items
    }
    /// Fetch /v1/models without reading the bearer credential in the reader.
    pub fn refresh(
        &mut self,
        http: &dyn HttpGet,
        config: &SourcesConfig,
        now: u64,
    ) -> SourceSnapshot<Route> {
        let result = fetch_snapshot(http, config, now);
        match result {
            Ok(s) => self.snapshot = s,
            Err(e) => self.snapshot.failed(e, now),
        }
        self.snapshot.clone()
    }
}
fn decode(
    bytes: &[u8],
    base_url: &str,
    key_env: Option<&str>,
    local: bool,
    now: u64,
) -> Result<SourceSnapshot<Route>, SourceError> {
    let v: Value =
        serde_json::from_slice(bytes).map_err(|_| SourceError::Decode("models response"))?;
    let data = v["data"]
        .as_array()
        .ok_or(SourceError::Decode("models list"))?;
    let mut snapshot = SourceSnapshot {
        fetched_ms: now,
        ..Default::default()
    };
    let mut ids = std::collections::BTreeSet::new();
    for v in data {
        let Some(id) = v["id"].as_str().filter(|s| valid_model_id(s)) else {
            snapshot.skipped += 1;
            continue;
        };
        if !ids.insert(id) {
            snapshot.skipped += 1;
            continue;
        }
        snapshot.items.push(Route {
            output_modalities: v.get("output_modalities").map(|v| {
                v.as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect()
                    })
                    .unwrap_or_default()
            }),
            id: id.into(),
            base_url: base_url.into(),
            api_key_env: key_env.map(str::to_owned),
            group: if local {
                "llama-swap".into()
            } else {
                id.split_once('/').map(|(g, _)| g).unwrap_or("alias").into()
            },
            context_length: v["context_length"].as_u64(),
            cost: if local && classify_cost(id, &v["pricing"]) == Cost::Unknown {
                Cost::Local
            } else {
                classify_cost(id, &v["pricing"])
            },
        });
    }
    Ok(snapshot)
}

/// Cost words and empty strings are never model IDs.
pub fn valid_model_id(id: &str) -> bool {
    !id.trim().is_empty()
        && !matches!(
            id.trim().to_ascii_lowercase().as_str(),
            "free" | "local" | "paid" | "unknown"
        )
}
impl Route {
    /// Whether the route can produce text for chat tasks.
    pub fn supports_text(&self) -> bool {
        self.output_modalities
            .as_ref()
            .is_none_or(|m| m.iter().any(|s| s.eq_ignore_ascii_case("text")))
    }
    /// Execution route using this catalog entry's endpoint and credential name.
    pub fn model_route(&self) -> hsk_types::ModelRoute {
        hsk_types::ModelRoute {
            base_url: self.base_url.clone(),
            model: self.id.clone(),
            api_key_env: self.api_key_env.clone(),
        }
    }
}
/// Normalize an endpoint to the OpenAI API root.
pub fn api_base(url: &str) -> String {
    let base = url.trim_end_matches('/');
    if base.ends_with("/v1") {
        base.into()
    } else {
        format!("{base}/v1")
    }
}
/// Fetch both live catalogs; failure of either refuses validation, with no stale fallback.
pub fn fetch_catalog(
    http: &dyn HttpGet,
    config: &SourcesConfig,
    now: u64,
) -> Result<Vec<Route>, SourceError> {
    Ok(fetch_snapshot(http, config, now)?.items)
}
fn fetch_snapshot(
    http: &dyn HttpGet,
    config: &SourcesConfig,
    now: u64,
) -> Result<SourceSnapshot<Route>, SourceError> {
    let mut result = SourceSnapshot {
        fetched_ms: now,
        ..Default::default()
    };
    let mut positions = std::collections::BTreeMap::new();
    for (url, key, local) in [
        (
            &config.router_url,
            (!config.router_key_env.is_empty()).then_some(config.router_key_env.as_str()),
            false,
        ),
        (&config.local_url, config.local_key_env.as_deref(), true),
    ] {
        let snapshot = fetch_endpoint(http, url, key, local, config.http_timeout_secs, now)?;
        result.skipped += snapshot.skipped;
        for route in snapshot.items {
            // An exact ID served locally takes the local endpoint, never a remote substitute.
            if let Some(index) = positions.get(&route.id).copied() {
                result.items[index] = route;
            } else {
                positions.insert(route.id.clone(), result.items.len());
                result.items.push(route);
            }
        }
    }
    Ok(result)
}
/// Fetch one exact endpoint catalog, without retaining any previous response.
pub fn fetch_endpoint(
    http: &dyn HttpGet,
    url: &str,
    key: Option<&str>,
    local: bool,
    timeout_secs: u64,
    now: u64,
) -> Result<SourceSnapshot<Route>, SourceError> {
    let base = api_base(url);
    let bytes = http.get(
        &format!("{base}/models"),
        key,
        Duration::from_secs(timeout_secs),
    )?;
    decode(&bytes, &base, key, local, now)
}
/// Refusal to dispatch against a fresh route catalog.
#[derive(Debug, thiserror::Error)]
pub enum RouteValidationError {
    /// A live list could not be fetched; no stale catalog can authorize dispatch.
    #[error("live route catalog unavailable: {0}")]
    Catalog(#[from] SourceError),
    /// Exact requested identifier was absent.
    #[error("route {0:?} is missing from the live catalog")]
    Missing(String),
    /// The catalog now advertises a different endpoint or credential for this ID.
    #[error("route {0:?} endpoint or credential changed; select it again")]
    Changed(String),
}
/// Validate every requested ID and endpoint against a newly fetched catalog.
pub fn validate_fresh(
    http: &dyn HttpGet,
    config: &SourcesConfig,
    routes: &[hsk_types::ModelRoute],
    now: u64,
) -> Result<Vec<Cost>, RouteValidationError> {
    let catalog = fetch_catalog(http, config, now)?;
    validate_catalog(&catalog, routes)
}
/// Validate exact IDs and endpoint metadata against an already fetched catalog.
pub fn validate_catalog(
    catalog: &[Route],
    routes: &[hsk_types::ModelRoute],
) -> Result<Vec<Cost>, RouteValidationError> {
    let mut costs = Vec::with_capacity(routes.len());
    for route in routes {
        let entry = catalog
            .iter()
            .find(|r| r.id == route.model && r.supports_text())
            .ok_or_else(|| RouteValidationError::Missing(route.model.clone()))?;
        if entry.model_route() != *route {
            return Err(RouteValidationError::Changed(route.model.clone()));
        }
        costs.push(entry.cost);
    }
    Ok(costs)
}

/// Outcome of exactly one minimal chat request, cached by the UI for this session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeResult {
    /// Requested ID.
    pub id: String,
    /// Transport or protocol error, absent on success.
    pub error: Option<String>,
    /// Elapsed milliseconds, including error responses.
    pub latency_ms: u64,
    /// Response's top-level model, if supplied by the server.
    pub served_model: Option<String>,
}
impl ProbeResult {
    /// Compact result for the route picker and text CLI.
    pub fn summary(&self) -> String {
        format!(
            "{} {}ms served {}",
            self.error.as_deref().unwrap_or("ok"),
            self.latency_ms,
            self.served_model.as_deref().unwrap_or("?")
        )
    }
}
/// Probe one catalog entry, with one output token, no retries, and a total 20-second deadline.
pub async fn probe(route: &Route, environment: &crate::Environment, approved: bool) -> ProbeResult {
    if let Gate::Confirm(error) =
        request_gate(RequestAction::Probe, &route.id, route.cost, approved, false)
    {
        return ProbeResult {
            id: route.id.clone(),
            error: Some(error),
            latency_ms: 0,
            served_model: None,
        };
    }
    probe_with_timeout(route, environment, Duration::from_secs(20)).await
}
async fn probe_with_timeout(
    route: &Route,
    environment: &crate::Environment,
    timeout: Duration,
) -> ProbeResult {
    let start = std::time::Instant::now();
    let result = async {
        if !valid_model_id(&route.id) {
            return Err("choose an exact model id".into());
        }
        let key = route
            .api_key_env
            .as_ref()
            .map(|name| {
                environment
                    .get(name)
                    .map_err(|_| "model credential unavailable".to_string())
            })
            .transpose()?;
        let client = hsk_llm::ChatClient::new(
            &route.base_url,
            key,
            hsk_llm::ClientConfig {
                timeout,
                connect_timeout: timeout,
                retry: hsk_llm::RetryPolicy {
                    max_attempts: 1,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .map_err(|e| e.to_string())?;
        client
            .chat(&hsk_llm::ChatRequest {
                model: route.id.clone(),
                messages: vec![hsk_llm::Message::User {
                    content: "Hi".into(),
                }],
                tools: vec![],
                temperature: None,
                max_tokens: Some(1),
            })
            .await
            .map_err(|e| e.to_string())
    };
    let result = match tokio::time::timeout(timeout, result).await {
        Ok(r) => r,
        Err(_) => Err("probe timed out".into()),
    };
    let (error, served_model) = match result {
        Ok(response) => (None, response.model),
        Err(e) => (Some(e), None),
    };
    ProbeResult {
        id: route.id.clone(),
        error,
        served_model,
        latency_ms: start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
    }
}
#[cfg(test)]
mod probe_tests {
    use super::*;
    #[tokio::test]
    async fn probe_timeout_no_retry() {
        let mock = hsk_mock::MockServer::start(hsk_mock::MockConfig {
            latency_ms: 1000,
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
        let r = probe_with_timeout(
            &route,
            &crate::Environment::default(),
            Duration::from_millis(50),
        )
        .await;
        assert!(r.error.unwrap().contains("timed out"));
        assert_eq!(mock.stats().requests_total, 1);
    }
}

#[cfg(test)]
mod filter_tests {
    use super::*;
    #[test]
    fn non_text_routes_excluded() {
        let s = decode(br#"{"data":[{"id":"speech","output_modalities":["audio"],"capabilities":["speech"]},{"id":"chat","output_modalities":["text"]},{"id":"legacy"}]}"#, "http://localhost/v1", None, false, 0).unwrap();
        assert_eq!(s.items.len(), 3);
        assert!(validate_catalog(&s.items, &[s.items[0].model_route()]).is_err());
        assert!(pinned(&s.items, &["speech".into()]).is_empty());
        let filtered = filter(&s.items, "", FilterMode::Prefix);
        assert_eq!(
            filtered.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["chat", "legacy"]
        );
    }
}
