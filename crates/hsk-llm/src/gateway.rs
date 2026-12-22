//! HK gateway v1. A rejected HTTP request is not by itself a pre-dispatch refusal.
use super::{ChatClient, ClientConfig, LlmError};
use reqwest::{Response, Url, header::HeaderMap};
use serde::Deserialize;

/// Accept only canonical v1 epoch and ordinal pairs.
pub fn valid_gateway_ticket(ticket: &str) -> bool {
    ticket.split_once('-').is_some_and(|(epoch, serial)| {
        epoch.len() == 32
            && epoch
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            && serial
                .parse::<u32>()
                .is_ok_and(|n| (1..=256).contains(&n) && serial == n.to_string())
    })
}

/// Recognize v1 refusals, with a bounded delay only for temporary conditions.
pub fn gateway_refusal(status: u16, code: &str, delay: Option<u64>) -> Option<&'static str> {
    Some(match (status, code, delay) {
        (429, "busy", Some(500)) => "busy",
        (429, "rate", Some(1..=60_000)) => "rate",
        (429, "exhausted", None) => "exhausted",
        (409, "stale", None) => "stale",
        (503, "catalog", None) => "catalog",
        (503, "price", None) => "price",
        (503, "checker", None) => "checker",
        (503, "lease", None) => "lease",
        (503, "review", None) => "review",
        (400, "invalid", None) => "invalid",
        (413, "too_large", None) => "too_large",
        _ => return None,
    })
}

impl ChatClient {
    /// Bind a zero-price request to one planning ticket on a trusted, authenticated loopback gateway.
    pub fn new_gateway(
        base_url: &str,
        api_key: String,
        model: &str,
        ticket: &str,
        cfg: ClientConfig,
    ) -> Result<Self, LlmError> {
        if !valid_gateway_ticket(ticket)
            || api_key.trim().is_empty()
            || !Url::parse(base_url).is_ok_and(|url| {
                url.scheme() == "http"
                    && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
                    && base_url == format!("{}/v1", url.origin().ascii_serialization())
            })
        {
            return Err(LlmError::InvalidRequest(
                "invalid HK gateway binding".into(),
            ));
        }
        let mut client = Self::new_zero_price(base_url, Some(api_key), model, cfg)?;
        client.gateway_ticket = Some(ticket.to_owned());
        Ok(client)
    }
}

fn unknown() -> LlmError {
    LlmError::Decode("unconfirmed gateway dispatch".into())
}

fn one<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, LlmError> {
    let mut entries = headers.get_all(name).iter();
    let value = entries
        .next()
        .map(|v| v.to_str().map_err(|_| unknown()))
        .transpose()?;
    if entries.next().is_some() {
        return Err(unknown());
    }
    Ok(value)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Refused {
    error: Detail,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Detail {
    code: String,
    stage: String,
    retry_after_ms: Option<u64>,
    #[serde(rename = "message")]
    _message: String,
}

pub(super) async fn verify(mut response: Response, ticket: &str) -> Result<Response, LlmError> {
    let h = response.headers();
    let status = response.status().as_u16();
    if one(h, "x-hk-ticket")? != Some(ticket) {
        return Err(unknown());
    }
    let stage = one(h, "x-hk-stage")?;
    let code = one(h, "x-hk-code")?;
    let retry = one(h, "x-hk-retry-ms")?;
    let after = one(h, "retry-after")?;
    if status == 200
        && stage == Some("settled")
        && code.is_none()
        && retry.is_none()
        && after.is_none()
    {
        return Ok(response);
    }
    if stage != Some("refused") {
        return Err(unknown());
    }
    let delay = retry
        .map(|s| s.parse::<u64>().map_err(|_| unknown()))
        .transpose()?;
    let code = gateway_refusal(status, code.ok_or_else(unknown)?, delay).ok_or_else(unknown)?;
    if retry != delay.map(|v| v.to_string()).as_deref()
        || after != delay.map(|v| v.div_ceil(1000).to_string()).as_deref()
    {
        return Err(unknown());
    }
    // A truncated or contradictory response keeps the reservation, even after valid headers.
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| unknown())? {
        if bytes.len().saturating_add(chunk.len()) > 1024 {
            return Err(unknown());
        }
        bytes.extend_from_slice(&chunk);
    }
    let body = serde_json::from_slice::<Refused>(&bytes)
        .map_err(|_| unknown())?
        .error;
    if body.stage != "refused" || body.code != code || body.retry_after_ms != delay {
        return Err(unknown());
    }
    Err(LlmError::GatewayRefused {
        code,
        retry_after_ms: delay,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const TICKET: &str = "0123456789abcdef0123456789abcdef-9";

    #[test]
    fn binding_requires_literal_loopback_and_canonical_ticket() {
        let client = |url: &str, key: &str, t: &str| {
            ChatClient::new_gateway(
                url,
                key.into(),
                "openrouter/org/chat:free",
                t,
                ClientConfig::default(),
            )
        };
        let good = "http://127.0.0.1:4511/v1";
        let c = client(good, "synthetic", TICKET).unwrap();
        assert_eq!(c.retry.max_attempts, 1);
        assert!(c.fallback_routes().is_empty());
        assert!(!format!("{c:?}").contains(TICKET));
        for url in [
            "https://example.org/v1",
            "http://localhost/v1",
            "http://x@127.0.0.1/v1",
            "http://127.0.0.1/v1?a=1",
        ] {
            assert!(client(url, "synthetic", TICKET).is_err());
        }
        assert!(client(good, " ", TICKET).is_err());
        for t in [
            TICKET.to_uppercase(),
            TICKET.replace("-9", "-09"),
            TICKET.replace("-9", "-257"),
            TICKET.replace("-9", "-0"),
            "abc-1".into(),
        ] {
            assert!(client(good, "synthetic", &t).is_err());
        }
    }

    async fn fixture(status: u16, headers: &str, body: &str) -> Response {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let wire = format!(
            "HTTP/1.1 {status} Fixture\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut req = [0; 1024];
            assert!(socket.read(&mut req).await.unwrap() > 0);
            socket.write_all(wire.as_bytes()).await.unwrap();
        });
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("http://{addr}/"))
            .send()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn only_an_unambiguous_bound_pre_dispatch_refusal_releases_budget() {
        let headers = format!(
            "x-hk-ticket: {TICKET}\r\nx-hk-stage: refused\r\nx-hk-code: rate\r\nx-hk-retry-ms: 2501\r\nretry-after: 3\r\n"
        );
        let body = r#"{"error":{"stage":"refused","code":"rate","message":"PRIVATE","retry_after_ms":2501}}"#;
        let refused = verify(fixture(429, &headers, body).await, TICKET)
            .await
            .unwrap_err();
        assert!(matches!(
            refused,
            LlmError::GatewayRefused {
                code: "rate",
                retry_after_ms: Some(2501)
            }
        ));
        assert!(!refused.is_retryable() && !refused.to_string().contains("PRIVATE"));
        for (status, h, b) in [
            (429, String::new(), body.to_string()),
            (429, headers.replace("-9", "-8"), body.into()),
            (429, headers.replace("refused", "pending"), body.into()),
            (429, headers.replace("2501", "60001"), body.into()),
            (
                429,
                headers.replace("retry-after: 3", "retry-after: 2"),
                body.into(),
            ),
            (
                429,
                format!("{headers}x-hk-ticket: {TICKET}\r\n"),
                body.into(),
            ),
            (
                429,
                format!("{headers}x-hk-stage: pending\r\n"),
                body.into(),
            ),
            (429, headers.clone(), body.replace("refused", "pending")),
            (429, headers.clone(), body.replace("2501", "2500")),
            (
                429,
                headers.clone(),
                body.replace("PRIVATE", &"x".repeat(1100)),
            ),
            (429, headers.clone(), String::new()),
            (503, headers.clone(), body.to_string()),
            (200, headers, body.to_string()),
        ] {
            let e = verify(fixture(status, &h, &b).await, TICKET)
                .await
                .unwrap_err();
            assert!(matches!(e, LlmError::Decode(_)));
            assert!(!e.is_retryable() && !e.to_string().contains("PRIVATE"));
        }
        let ok = format!("x-hk-ticket: {TICKET}\r\nx-hk-stage: settled\r\n");
        assert!(verify(fixture(200, &ok, "{}").await, TICKET).await.is_ok());
        assert!(verify(fixture(200, "", "{}").await, TICKET).await.is_err());
    }
}
