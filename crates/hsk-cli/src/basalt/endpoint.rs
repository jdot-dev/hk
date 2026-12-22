use crate::brief::safe_id;
use anyhow::{Context, Result, ensure};
use hsk_sources::Environment;
use reqwest::{Client, Url, redirect};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// A loopback-only client for preflight checks and accounting.
pub(crate) struct Endpoint {
    root: String,
    client: Client,
    key: Option<String>,
}

/// One sanitized Basalt catalog entry.
#[derive(Serialize)]
pub(crate) struct Model {
    /// Exact model alias.
    pub id: String,
    /// Server or proxy advertising this entry.
    pub source: String,
    /// Catalog state without an active model probe.
    pub state: String,
    /// Context limit advertised by the catalog.
    pub context_length: Option<u64>,
}

/// Server-side worker capacity and demand at the last observation.
#[derive(Deserialize, Serialize)]
pub(crate) struct Slots {
    /// Actual capacity, after the engine applies resource limits.
    pub serving: usize,
    /// Currently active generations across all clients.
    pub running: u64,
    /// Waiting generations across all clients.
    pub queued: u64,
}

#[derive(Deserialize, Serialize)]
struct Activity {
    in_flight: u64,
}

/// Allowlisted status fields for a verified loaded model.
#[derive(Deserialize, Serialize)]
pub(crate) struct Loaded {
    service: String,
    /// Active model alias.
    pub model: String,
    /// Reported engine version, if present.
    pub engine: Option<String>,
    loaded: bool,
    #[serde(default)]
    asleep: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    paused: bool,
    #[serde(default)]
    loading: bool,
    /// Actual serving limit and current load.
    pub concurrency: Slots,
    #[serde(skip_serializing_if = "Option::is_none")]
    activity: Option<Activity>,
    cache_max_tokens: Option<u64>,
    #[serde(skip)]
    prefix: String,
}

const PAUSED: &str = "Basalt paused by operator";

impl Endpoint {
    /// Preserve the operator's pause without exposing server error text.
    pub(crate) fn readiness_note(error: anyhow::Error) -> &'static str {
        if error.downcast_ref::<&'static str>() == Some(&PAUSED) {
            PAUSED
        } else {
            "Basalt model offline or changed"
        }
    }

    /// Validate the origin and resolve an explicitly named credential.
    pub fn new(raw: &str, key: Option<&str>, env: &Environment) -> Result<Self> {
        let mut url = Url::parse(raw).context("invalid local Basalt URL")?;
        if url.host_str() == Some("localhost") {
            url.set_host(Some("127.0.0.1"))?;
        }
        ensure!(
            url.scheme() == "http"
                && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
                && url.username().is_empty()
                && url.password().is_none()
                && url.fragment().is_none()
                && url.query().is_none()
                && matches!(url.path(), "/" | "/v1" | "/v1/"),
            "use an HTTP loopback origin or /v1 URL without credentials, query or fragment"
        );
        let key = if let Some(name) = key {
            ensure!(
                !name.is_empty()
                    && !name.as_bytes()[0].is_ascii_digit()
                    && name.bytes().all(|c| c == b'_' || c.is_ascii_alphanumeric()),
                "pass a variable name to --api-key-env"
            );
            let value = env.get(name).context("missing local Basalt key variable")?;
            ensure!(!value.trim().is_empty(), "empty local Basalt key variable");
            Some(value)
        } else {
            None
        };
        let client = Client::builder()
            .no_proxy()
            .redirect(redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(5))
            .build()?;
        Ok(Self {
            root: url.origin().ascii_serialization(),
            client,
            key,
        })
    }

    /// Canonical chat API prefix for every leaf in the run.
    pub fn base_url(&self) -> String {
        format!("{}/v1", self.root)
    }

    async fn response(&self, path: &str) -> Result<reqwest::Response> {
        let mut req = self.client.get(format!("{}{path}", self.root));
        if let Some(key) = &self.key {
            req = req.bearer_auth(key);
        }
        Ok(req.send().await?)
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let response = self.response(path).await?;
        ensure!(
            response.status().is_success(),
            "Basalt {path} returned {}",
            response.status()
        );
        Self::bounded(response, path).await
    }

    /// Keep the v1 status and planning metadata for dedicated gateway admission.
    pub(crate) async fn gateway_catalog(&self) -> Result<(u16, Value)> {
        let path = "/v1/models";
        let response = self.response(path).await?;
        Ok((
            response.status().as_u16(),
            Self::bounded(response, path).await?,
        ))
    }

    async fn bounded<T: DeserializeOwned>(
        mut response: reqwest::Response,
        path: &str,
    ) -> Result<T> {
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            ensure!(
                bytes.len() + chunk.len() <= 4 * 1024 * 1024,
                "oversized Basalt metadata"
            );
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).with_context(|| format!("invalid Basalt response at {path}"))
    }

    /// Read the bounded loopback catalog before adapter-specific eligibility checks.
    pub(crate) async fn catalog_rows(&self) -> Result<Vec<Value>> {
        #[derive(Deserialize)]
        struct Catalog {
            data: Vec<Value>,
        }
        let response: Catalog = self.get("/v1/models").await?;
        Ok(response.data)
    }

    /// Read the catalog without probing individual models.
    pub async fn catalog(&self) -> Result<Vec<Model>> {
        let mut models = Vec::new();
        for item in self.catalog_rows().await? {
            let Some(id) = item["id"].as_str().filter(|s| safe_id(s)) else {
                continue;
            };
            let source = item["owned_by"].as_str().unwrap_or_default();
            let tagged = |s: &str| {
                s.split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|word| word.eq_ignore_ascii_case("basalt"))
            };
            if !(source == "basalt"
                || source == "llama-swap"
                    && (tagged(id) || item["name"].as_str().is_some_and(tagged)))
            {
                continue;
            }
            let state = if item["asleep"] == true {
                "asleep"
            } else {
                item["status"]["value"]
                    .as_str()
                    .filter(|s| safe_id(s))
                    .unwrap_or("unknown")
            };
            models.push(Model {
                id: id.to_owned(),
                source: source.to_owned(),
                state: state.to_owned(),
                context_length: item["context_length"].as_u64(),
            });
        }
        models.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(models)
    }

    /// Confirm the exact selected alias and the available slot count.
    pub async fn loaded(&self, models: &[Model], requested: Option<&str>) -> Result<Loaded> {
        let mut matching = models.iter().filter(|m| {
            m.state == "loaded" && requested.is_none_or(|id| id == "auto" || id == m.id)
        });
        let selected = matching
            .next()
            .context("no matching loaded Basalt model. See 'hk basalt models'")?;
        ensure!(
            matching.next().is_none(),
            "multiple loaded Basalt models. Select one exact --model"
        );
        // Only query an explicitly loaded entry. Never probe cold aliases to discover capabilities.
        let prefix = if selected.source == "llama-swap" {
            format!("/upstream/{}", selected.id)
        } else {
            String::new()
        };
        let mut status: Loaded = self.get(&format!("{prefix}/v1/status")).await?;
        if status.service == "basalt" && status.model == selected.id && status.paused {
            return Err(anyhow::Error::msg(PAUSED));
        }
        ensure!(
            status.service == "basalt"
                && status.model == selected.id
                && status.loaded
                && !status.asleep
                && !status.loading
                && status.concurrency.serving > 0,
            "Basalt identity or readiness changed for {}",
            selected.id
        );
        status.engine = status
            .engine
            .filter(|v| !v.is_empty() && v.len() <= 128 && v.bytes().all(|c| c.is_ascii_graphic()));
        status.prefix = prefix;
        Ok(status)
    }

    /// Wait for an idle observation without starting a run or reserving a slot.
    pub async fn wait_idle(
        &self,
        mut status: Loaded,
        seconds: u32,
        cancel: &CancellationToken,
    ) -> Result<Loaded> {
        let wait = async {
            while status.concurrency.running != 0
                || status.concurrency.queued != 0
                || status.activity.as_ref().is_some_and(|a| a.in_flight != 0)
            {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let next = self
                    .loaded(&self.catalog().await?, Some(&status.model))
                    .await?;
                ensure!(
                    next.engine == status.engine && next.prefix == status.prefix,
                    "Basalt engine changed while waiting"
                );
                status = next;
            }
            Ok(status)
        };
        tokio::select! {
            _ = cancel.cancelled() => anyhow::bail!("Basalt wait cancelled"),
            result = tokio::time::timeout(Duration::from_secs(seconds.into()), wait) =>
                result.context("Basalt still busy, no tasks started")?,
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Totals {
    since: u64,
    requests: u64,
    prompt: u64,
    reused: u64,
    written: u64,
    prompt_ms: f64,
    decode_ms: f64,
}

#[derive(Deserialize)]
struct Metrics {
    engine: Engine,
    totals: Totals,
}

#[derive(Deserialize)]
struct Engine {
    model: String,
    commit: Option<String>,
}

/// Accept only a full or abbreviated hexadecimal commit ID from a server or ledger.
pub(super) fn valid_commit(id: &str) -> bool {
    (7..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Process-wide counters, kept separate from HK's local event totals.
#[derive(Serialize)]
pub(crate) struct Usage<'a> {
    scope: &'static str,
    commit: Option<String>,
    status: &'a Loaded,
    totals: Totals,
}

impl Loaded {
    /// Count work that has reached the server even before generation starts.
    pub(crate) fn has_capacity(&self) -> bool {
        let slots = &self.concurrency;
        let active = self.activity.as_ref().map_or(0, |a| a.in_flight);
        slots.queued == 0 && active.max(slots.running) < slots.serving as u64
    }

    async fn metrics(&self, endpoint: &Endpoint) -> Result<Metrics> {
        endpoint
            .get(&format!("{}/metrics?model={}", self.prefix, self.model))
            .await
    }

    fn verify(&self, metrics: Metrics) -> Result<Usage<'_>> {
        ensure!(
            metrics.engine.model == self.model,
            "Basalt metrics model changed"
        );
        Ok(Usage {
            scope: "all_clients",
            commit: metrics.engine.commit.filter(|id| valid_commit(id)),
            status: self,
            totals: metrics.totals,
        })
    }

    /// Missing metrics are optional at admission. A conflicting model identity is fatal.
    pub async fn build_commit(&self, endpoint: &Endpoint) -> Result<Option<String>> {
        let Ok(metrics) = self.metrics(endpoint).await else {
            return Ok(None);
        };
        Ok(self.verify(metrics)?.commit)
    }

    /// Require this model's counters for a live usage query.
    pub async fn usage(&self, endpoint: &Endpoint) -> Result<Usage<'_>> {
        self.verify(self.metrics(endpoint).await?)
    }
}

impl Usage<'_> {
    /// Label the global counters clearly in both output formats.
    pub fn print(&self, json: bool) -> Result<()> {
        if json {
            println!("{}", serde_json::to_string_pretty(self)?);
        } else {
            let s = &self.status.concurrency;
            let t = &self.totals;
            println!(
                "{}  Basalt {}  commit={}  slots={}  running={}  queued={}",
                self.status.model,
                self.status.engine.as_deref().unwrap_or("unknown"),
                self.commit.as_deref().unwrap_or("unknown"),
                s.serving,
                s.running,
                s.queued
            );
            println!(
                "All clients since {} (Unix)  requests={}  prompt={}  cached={}  completion={}",
                t.since, t.requests, t.prompt, t.reused, t.written
            );
        }
        Ok(())
    }
}
