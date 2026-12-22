//! Fresh eligibility checks. No cached prices, cold model probes, native CLIs or general router aliases.
use super::{
    gateway::{Hold, Window},
    policy::{Kind, Model, Provider, capability},
    store::Budget,
};
use crate::basalt::Endpoint;
use anyhow::{Result, ensure};
use hsk_llm::{ChatClient, ClientConfig, RetryPolicy, is_zero_price};
use hsk_sources::Environment;
use hsk_types::TaskSpec;
use serde_json::Value;
use std::{
    fs::{self, File, OpenOptions},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::PathBuf,
    time::Duration,
};

// Lock files are stable. Kernel locks are released even on SIGKILL. A server can also
// have interactive clients that don't participate, so retain the live occupancy check.
fn lease(env: &Environment, url: &str, serving: usize) -> Result<Option<File>> {
    let state = env
        .get("XDG_STATE_HOME")
        .map(PathBuf::from)
        .ok()
        .filter(|p| p.is_absolute())
        .or_else(|| {
            env.get("HOME")
                .ok()
                .map(|s| PathBuf::from(s).join(".local/state"))
        })
        .ok_or_else(|| anyhow::anyhow!("no HK state directory"))?;
    ensure!(state.is_absolute(), "invalid HK state directory");
    let root = state.join("hsk/basalt-slots");
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&root)?;
    let key = hsk_types::sha256_hex(url.as_bytes());
    for slot in 0..serving.min(64) {
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(root.join(format!("{key}-{slot}")))?;
        match f.try_lock() {
            Ok(()) => return Ok(Some(f)),
            Err(fs::TryLockError::WouldBlock) => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(None)
}

pub(super) fn free(rows: &[Value], model: &str) -> bool {
    let mut matches = rows
        .iter()
        .filter(|item| item["id"].as_str() == Some(model));
    let Some(item) = matches.next() else {
        return false;
    };
    let Some(prices) = item["pricing"].as_object() else {
        return false;
    };
    matches.next().is_none()
        && prices.contains_key("prompt")
        && prices.contains_key("completion")
        && prices.values().all(is_zero_price)
        && item
            .get("output_modalities")
            .is_none_or(|v| v.as_array().is_some_and(|a| a.iter().any(|m| m == "text")))
        && !["fallback", "fallbacks", "combo", "routes"]
            .iter()
            .any(|k| item.get(k).is_some())
}

pub(super) struct Grant {
    pub model: String,
    pub slot: Option<File>,
    pub ticket: Option<String>,
}

pub(super) enum Admission {
    Ready(Grant),
    Busy,
    Hold(Hold),
}

/// The same metadata-only check serves both the preview and actual admission.
pub(super) struct Ready {
    pub models: Vec<String>,
    pub serving: Option<usize>,
    pub busy: bool,
    pub window: Option<Window>,
}

impl Provider {
    pub fn supports(&self, t: &TaskSpec, private: bool) -> bool {
        (!private || self.kind == Kind::Basalt) && self.models.iter().any(|m| matches_task(m, t))
    }

    pub async fn inspect(&self, env: &Environment, pinned: Option<&str>) -> Result<Ready, Hold> {
        let endpoint = Endpoint::new(&self.base_url, self.api_key_env.as_deref(), env)
            .map_err(|_| "credential unavailable")?;
        match self.kind {
            Kind::Basalt => {
                let catalog = endpoint
                    .catalog()
                    .await
                    .map_err(|_| "Basalt catalog unavailable")?;
                let id = pinned.unwrap_or(&self.models[0].id);
                let status = endpoint
                    .loaded(&catalog, Some(id))
                    .await
                    .map_err(Endpoint::readiness_note)?;
                let busy = !status.has_capacity();
                Ok(Ready {
                    models: vec![status.model],
                    serving: Some(status.concurrency.serving),
                    busy,
                    window: None,
                })
            }
            Kind::Gateway => {
                let model = &self.models[0].id;
                let (status, body) = endpoint
                    .gateway_catalog()
                    .await
                    .map_err(|_| "gateway catalog unavailable")?;
                let window = Window::read(status, body, model)?;
                if self.require_rattle && !window.capacity.rattle {
                    return Err("gateway Rattle checks required".into());
                }
                Ok(Ready {
                    models: vec![model.clone()],
                    serving: None,
                    busy: window.capacity.rate_remaining == 0,
                    window: Some(window),
                })
            }
            Kind::Omniroute => {
                let rows = endpoint
                    .catalog_rows()
                    .await
                    .map_err(|_| "router catalog unavailable")?;
                let models: Vec<_> = self
                    .models
                    .iter()
                    .filter(|m| free(&rows, &m.id))
                    .map(|m| m.id.clone())
                    .collect();
                if models.is_empty() {
                    return Err("no exact model with verified zero prices".into());
                }
                Ok(Ready {
                    models,
                    serving: None,
                    busy: false,
                    window: None,
                })
            }
        }
    }

    pub async fn admit(
        &self,
        task: &TaskSpec,
        budget: &mut Budget,
        window: &mut Option<Window>,
        env: &Environment,
        running: usize,
    ) -> Admission {
        let gateway_grant = |ticket| {
            Admission::Ready(Grant {
                model: self.models[0].id.clone(),
                slot: None,
                ticket: Some(ticket),
            })
        };
        if self.kind == Kind::Gateway
            && let Some(ticket) = window.as_mut().and_then(Window::take)
        {
            return gateway_grant(ticket);
        }
        let ready = match self.inspect(env, budget.loaded.as_deref()).await {
            Ok(r) => r,
            Err(note) => return Admission::Hold(note),
        };
        if let Some(mut fresh) = ready.window {
            budget.gateway = Some(fresh.capacity.clone());
            if ready.busy {
                return Admission::Hold(Hold {
                    note: "rate limited",
                    delay: Some(fresh.capacity.rate_next_ms),
                });
            }
            let Some(ticket) = fresh.take() else {
                return Admission::Hold("gateway window expired".into());
            };
            *window = Some(fresh);
            return gateway_grant(ticket);
        }
        if let Some(serving) = ready.serving {
            if ready.busy || running >= serving {
                return Admission::Busy;
            }
            return match lease(env, &self.base_url, serving) {
                Ok(Some(slot)) => Admission::Ready(Grant {
                    model: ready.models[0].clone(),
                    slot: Some(slot),
                    ticket: None,
                }),
                Ok(None) => Admission::Busy,
                Err(_) => Admission::Hold("cannot lock local serving slot".into()),
            };
        }
        let count = self.models.len();
        for offset in 0..count {
            let m = &self.models[(budget.calls as usize % count + running + offset) % count];
            if matches_task(m, task) && ready.models.contains(&m.id) {
                return Admission::Ready(Grant {
                    model: m.id.clone(),
                    slot: None,
                    ticket: None,
                });
            }
        }
        Admission::Hold("no exact zero-price model for this task".into())
    }

    pub fn client(&self, spec: &TaskSpec, env: &Environment) -> Result<ChatClient> {
        let key = self.api_key_env.as_ref().map(|n| env.get(n)).transpose()?;
        ensure!(
            key.as_ref().is_none_or(|k| !k.trim().is_empty()),
            "empty credential"
        );
        let cfg = ClientConfig {
            retry: RetryPolicy {
                max_attempts: 1,
                ..Default::default()
            },
            timeout: Duration::from_secs(spec.limits.wall_clock_secs),
            ..Default::default()
        };
        Ok(match self.kind {
            Kind::Basalt => ChatClient::new(&self.base_url, key, cfg)?,
            Kind::Gateway => ChatClient::new_gateway(
                &self.base_url,
                key.ok_or_else(|| anyhow::anyhow!("missing gateway credential"))?,
                &spec.route.model,
                spec.metadata
                    .get("hk.gateway_ticket")
                    .ok_or_else(|| anyhow::anyhow!("missing gateway ticket"))?,
                cfg,
            )?,
            Kind::Omniroute => {
                ChatClient::new_zero_price(&self.base_url, key, &spec.route.model, cfg)?
            }
        })
    }
}

fn matches_task(model: &Model, task: &TaskSpec) -> bool {
    model.capabilities.iter().any(|c| c == capability(task))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_name_alone_never_proves_price() {
        let id = "openrouter/test/a:free";
        let good = json!({"id":id, "pricing":{"prompt":"0.00","completion":0,"request":0}});
        assert!(free(std::slice::from_ref(&good), id));
        assert!(!free(&[good.clone(), good.clone()], id));
        assert!(!free(&[good], "openrouter/test/b:free"));
        for pricing in [
            json!(null),
            json!({}),
            json!({"prompt":0}),
            json!({"prompt":0,"completion":0,"reasoning":"?"}),
            json!({"prompt":0,"completion":0,"request":0.00001}),
            json!({"prompt":0,"completion":"1e-999"}),
        ] {
            assert!(!free(&[json!({"id":id,"pricing":pricing})], id));
        }
    }
}
