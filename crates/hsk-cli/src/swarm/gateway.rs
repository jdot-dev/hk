//! A small planning window saves metadata round trips. The gateway still checks
//! the ticket, ledger, lease, exact model and live price on every POST.
use super::{admission::free, store::now};
use hsk_llm::{gateway_refusal, valid_gateway_ticket};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::{Duration, Instant};

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct Capacity {
    pub observed_at_ms: u64,
    pub remaining: u32,
    pub rate_remaining: u32,
    pub rate_next_ms: u64,
    pub lease_expires_at: Option<u64>,
    pub rattle: bool,
}

#[derive(Deserialize)]
struct Plan {
    version: u32,
    epoch: String,
    next: u32,
    remaining: u32,
    concurrency: u32,
    window: u32,
    rate_remaining: u32,
    rate_next_ms: u64,
    rate_limit: u32,
    lease_expires_at: Option<u64>,
    rattle: bool,
}

// Only this process may spend the hint. Restart, refusal and uncertainty discard it.
pub(super) struct Window {
    fetched: Instant,
    epoch: String,
    next: u32,
    left: u32,
    pub capacity: Capacity,
}

#[derive(Debug)]
pub(super) struct Hold {
    pub note: &'static str,
    pub delay: Option<u64>,
}

impl From<&'static str> for Hold {
    fn from(note: &'static str) -> Self {
        Self { note, delay: None }
    }
}

pub(super) fn reason(code: &str) -> &'static str {
    match code {
        "busy" => "gateway busy",
        "rate" => "rate limited",
        "exhausted" => "gateway budget exhausted",
        "stale" => "gateway changed, refresh required",
        "catalog" => "gateway catalog unavailable",
        "price" => "gateway zero price unavailable",
        "checker" => "gateway Rattle check failed",
        "lease" => "gateway credential lease closed",
        "review" => "gateway needs reconciliation",
        "invalid" | "too_large" => "gateway rejected request format or size",
        _ => "gateway unavailable",
    }
}

impl Window {
    pub fn read(status: u16, mut body: Value, id: &str) -> Result<Self, Hold> {
        if status != 200 {
            let error = &body["error"];
            let delay = error["retry_after_ms"].as_u64();
            if error["stage"] == "refused"
                && let Some(code) = error["code"]
                    .as_str()
                    .and_then(|c| gateway_refusal(status, c, delay))
            {
                return Err(Hold {
                    note: reason(code),
                    delay,
                });
            }
            return Err("gateway unavailable".into());
        }
        let invalid = "invalid gateway planning data";
        if !body["data"]
            .as_array()
            .is_some_and(|rows| rows.len() == 1 && free(rows, id))
        {
            return Err("no exact gateway model with verified zero prices".into());
        }
        let plan: Plan = serde_json::from_value(body["hk"].take()).map_err(|_| invalid)?;
        let at = now();
        if plan.version != 1
            || plan.concurrency != 1
            || !valid_gateway_ticket(&format!("{}-{}", plan.epoch, plan.next))
            || !(1..=257 - plan.next).contains(&plan.remaining)
            || plan.rate_limit != 30
            || plan.rate_remaining > plan.rate_limit
            || plan.rate_next_ms > 60_000
            || (plan.rate_next_ms == 0) != (plan.rate_remaining == plan.rate_limit)
            || plan.window != plan.remaining.min(plan.rate_remaining).min(4)
            || plan.lease_expires_at.is_some_and(|t| t <= at / 1000)
        {
            return Err(invalid.into());
        }
        Ok(Self {
            fetched: Instant::now(),
            epoch: plan.epoch,
            next: plan.next,
            left: plan.window,
            capacity: Capacity {
                observed_at_ms: at,
                remaining: plan.remaining,
                rate_remaining: plan.rate_remaining,
                rate_next_ms: plan.rate_next_ms,
                lease_expires_at: plan.lease_expires_at,
                rattle: plan.rattle,
            },
        })
    }

    pub fn take(&mut self) -> Option<String> {
        if self.left == 0
            || self.fetched.elapsed() >= Duration::from_secs(2)
            || self
                .capacity
                .lease_expires_at
                .is_some_and(|t| t <= now() / 1000)
        {
            return None;
        }
        let ticket = format!("{}-{}", self.epoch, self.next);
        self.next += 1;
        self.left -= 1;
        Some(ticket)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ID: &str = "openrouter/example/model:free";

    fn data() -> Value {
        json!({
            "data":[{"id":ID,"pricing":{"prompt":0,"completion":0}}],
            "hk":{"version":1,"epoch":"0123456789abcdef0123456789abcdef","next":1,
                "remaining":256,"concurrency":1,"rate_limit":30,"rate_remaining":29,
                "rate_next_ms":60000,"window":4,"rattle":true,"lease_expires_at":null}
        })
    }

    #[test]
    fn bounded_advisory_tickets_are_never_reused_or_taken_after_expiry() {
        let mut w = Window::read(200, data(), ID).unwrap();
        for n in 1..=4 {
            assert_eq!(
                w.take(),
                Some(format!("0123456789abcdef0123456789abcdef-{n}"))
            );
        }
        assert!(w.take().is_none());
        let mut w = Window::read(200, data(), ID).unwrap();
        w.fetched = Instant::now() - Duration::from_secs(3);
        assert!(w.take().is_none());
        for (key, bad) in [
            ("next", json!(0)),
            ("next", json!(u32::MAX)),
            ("next", json!(2)),
            ("version", json!(2)),
            ("concurrency", json!(2)),
            ("epoch", json!("bad")),
            ("window", json!(5)),
            ("remaining", json!(0)),
            ("rate_next_ms", json!(60001)),
            ("rate_remaining", json!(31)),
            ("lease_expires_at", json!(1)),
            ("rattle", Value::Null),
        ] {
            let mut v = data();
            v["hk"][key] = bad;
            assert!(Window::read(200, v, ID).is_err(), "{key}");
        }
        let mut v = data();
        v["hk"]["rate_remaining"] = json!(0);
        v["hk"]["window"] = json!(0);
        let mut w = Window::read(200, v, ID).unwrap();
        assert!(w.take().is_none());
        let mut v = data();
        v["data"][0]["pricing"]["request"] = json!("0.1");
        assert!(Window::read(200, v, ID).is_err());
    }
}
