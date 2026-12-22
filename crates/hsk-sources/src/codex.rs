//! Recent rollout metadata and quota only; message bodies are never deserialized.
use crate::{
    FleetItem, ItemState, SourceError, SourceKind, SourceSnapshot, SourcesConfig,
    quota::{QuotaSample, QuotaStatus},
    util,
    visibility::{Origin, Visibility, nonempty},
};
use jiff::{SignedDuration, Timestamp, civil::Date, tz::Offset};
use serde::Deserialize;
use std::{collections::BTreeMap, path::PathBuf};

#[derive(Deserialize)]
struct MetaLine {
    #[serde(rename = "type")]
    kind: String,
    payload: Meta,
}
#[derive(Deserialize)]
struct Meta {
    id: String,
    #[serde(default)]
    cwd: String,
    #[serde(default)]
    model_provider: String,
}
#[derive(Deserialize)]
struct EventLine {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default, deserialize_with = "stamp")]
    timestamp: Option<String>,
    #[serde(default)]
    payload: EventPayload,
}
// A record timestamp is kept only when it is a short string; any other value is dropped.
fn stamp<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(s) if s.len() <= 40 => Some(s),
        _ => None,
    })
}
#[derive(Deserialize, Default)]
struct EventPayload {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    rate_limits: serde_json::Value,
}

fn number(v: &serde_json::Value, key: &str) -> Option<f64> {
    v.get(key)
        .and_then(serde_json::Value::as_f64)
        .filter(|n| n.is_finite())
}
// Normalize every known rate-limit shape to one window: the longest one reported (weekly when a
// short and a weekly window are both present), from `primary` or `secondary`. `resets_at` is
// epoch seconds; the older relative `resets_in_seconds` is resolved against the record time.
fn normalize(limits: &serde_json::Value, recorded_ms: Option<u64>) -> serde_json::Value {
    let window = ["primary", "secondary"]
        .into_iter()
        .filter_map(|name| limits.get(name))
        .filter(|w| number(w, "used_percent").is_some_and(|n| (0.0..=100.0).contains(&n)))
        .enumerate()
        // Longest window first; on a tie or without lengths, `primary`.
        .max_by(|(ai, a), (bi, b)| {
            let len = |w: &serde_json::Value| number(w, "window_minutes").unwrap_or(0.0);
            len(a).total_cmp(&len(b)).then(bi.cmp(ai))
        })
        .map(|(_, w)| w);
    let Some(window) = window else {
        return serde_json::Value::Null;
    };
    let resets_at = number(window, "resets_at")
        .or_else(|| Some(recorded_ms? as f64 / 1000.0 + number(window, "resets_in_seconds")?))
        .filter(|n| *n > 0.0 && *n < 1e11)
        .map(|n| n as i64);
    let minutes = number(window, "window_minutes")
        .filter(|n| *n > 0.0 && *n < 1e9)
        .map(|n| n as u64);
    let plan = limits
        .get("plan_type")
        .and_then(serde_json::Value::as_str)
        // A short identifier only; anything else is dropped rather than stored.
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 32
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
        });
    serde_json::json!({"type":"event_msg","timestamp_ms":recorded_ms,"payload":{"type":"token_count","rate_limits":{
        "primary":{"used_percent":number(window, "used_percent"),"window_minutes":minutes,"resets_at":resets_at},
        "plan_type":plan}}})
}

// Decode only catalog metadata; serde skips message fields without allocating them.
pub(crate) fn decode_record(bytes: &[u8]) -> Result<Option<serde_json::Value>, serde_json::Error> {
    let event: EventLine = serde_json::from_slice(bytes)?;
    if event.kind == "session_meta" {
        let meta: MetaLine = serde_json::from_slice(bytes)?;
        Ok(Some(serde_json::json!({"type":"session_meta", "payload": {
            "id": meta.payload.id, "cwd": meta.payload.cwd, "model_provider": meta.payload.model_provider
        }})))
    } else if event.kind == "event_msg" && event.payload.kind == "token_count" {
        let recorded = event
            .timestamp
            .as_deref()
            .and_then(|s| hsk_hermes::time::iso_to_millis(s).ok())
            .and_then(|n| u64::try_from(n).ok());
        Ok(Some(normalize(&event.payload.rate_limits, recorded)).filter(|v| !v.is_null()))
    } else {
        Ok(None)
    }
}
// Rebuild a sample from a record already normalized by `decode_record`.
fn sample(record: &serde_json::Value, modified: u64) -> Option<QuotaSample> {
    let limits = record.pointer("/payload/rate_limits")?;
    let window = limits.get("primary")?;
    Some(QuotaSample {
        used_percent: number(window, "used_percent").filter(|n| (0.0..=100.0).contains(n))?,
        window_minutes: window
            .get("window_minutes")
            .and_then(serde_json::Value::as_u64),
        resets_at: window.get("resets_at").and_then(serde_json::Value::as_i64),
        plan_type: limits
            .get("plan_type")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        recorded_ms: record
            .get("timestamp_ms")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(modified),
        source_modified_ms: modified,
    })
}
fn rollout_name(path: &std::path::Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|name| name.starts_with("rollout-") && name.ends_with(".jsonl"))
}
fn numeric(path: &std::path::Path) -> Option<u32> {
    let name = path.file_name()?.to_str()?;
    (!name.is_empty() && name.len() <= 4 && name.bytes().all(|b| b.is_ascii_digit()))
        .then(|| name.parse().ok())?
}
// List rollouts under `root/YYYY/MM/DD` for start days back to `oldest`, plus any directly under
// the root. A session keeps appending to the file in the directory of the day it started, so the
// directory date says nothing about recency: callers order by modification time.
fn discover(root: &std::path::Path, oldest: Date) -> Result<Vec<(u64, PathBuf)>, SourceError> {
    let mut files = vec![];
    let mut keep = |path: PathBuf| {
        if rollout_name(&path) {
            files.push((util::modified(&path), path));
        }
    };
    for year in util::entries(root)? {
        let Some(y) = numeric(&year) else {
            keep(year);
            continue;
        };
        if i64::from(y) < i64::from(oldest.year()) {
            continue;
        }
        for month in util::entries(&year)? {
            let Some(m) = numeric(&month) else { continue };
            if (i64::from(y), i64::from(m)) < (i64::from(oldest.year()), i64::from(oldest.month()))
            {
                continue;
            }
            for day in util::entries(&month)? {
                let Some(d) = numeric(&day) else { continue };
                let (Ok(year), Ok(month), Ok(day_of_month)) =
                    (i16::try_from(y), i8::try_from(m), i8::try_from(d))
                else {
                    continue;
                };
                if Date::new(year, month, day_of_month)
                    .ok()
                    .is_none_or(|date| date < oldest)
                {
                    continue;
                }
                for path in util::entries(&day)? {
                    keep(path);
                }
            }
        }
    }
    Ok(files)
}

/// Cached recent sessions with a separately exposed newest quota sample.
#[derive(Debug, Default)]
pub struct CodexReader {
    cache: BTreeMap<PathBuf, (FleetItem, Option<QuotaSample>)>,
    snapshot: SourceSnapshot,
    quota: QuotaStatus,
    cursors: BTreeMap<PathBuf, crate::runs::Cursor>,
}
impl CodexReader {
    /// Cached session rows.
    pub fn items(&self) -> &[FleetItem] {
        &self.snapshot.items
    }
    /// Used percentage of the newest quota sample.
    pub fn weekly_used_percent(&self) -> Option<f64> {
        self.quota.sample.as_ref().map(|s| s.used_percent)
    }
    /// Newest quota sample across the newest rollouts, or the reason there is none.
    pub fn quota(&self) -> &QuotaStatus {
        &self.quota
    }
    /// Read the newest N rollouts by modification time, whatever day directory they started in.
    pub fn refresh(&mut self, config: &SourcesConfig, now: u64) -> SourceSnapshot {
        match self.read(config, now) {
            Ok(snapshot) => self.snapshot = snapshot,
            Err(e) => {
                self.snapshot.failed(e, now);
                let before = self.snapshot.items.len();
                Visibility::new(config).retain(&mut self.snapshot.items);
                if self.snapshot.items.len() != before {
                    self.quota = QuotaStatus::unknown("sessions became private");
                }
            }
        }
        self.snapshot.clone()
    }
    fn read(&mut self, config: &SourcesConfig, now: u64) -> Result<SourceSnapshot, SourceError> {
        let now_i64 = i64::try_from(now).map_err(|_| SourceError::Decode("clock"))?;
        let instant =
            Timestamp::from_millisecond(now_i64).map_err(|_| SourceError::Decode("clock"))?;
        let lookback = SignedDuration::from_hours(i64::from(config.codex_lookback_days) * 24);
        let oldest = Offset::UTC
            .to_datetime(instant)
            .date()
            .saturating_sub(lookback);
        let mut files = discover(&config.codex_sessions, oldest)?;
        files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        files.truncate(config.codex_limit);
        self.cache
            .retain(|path, _| files.iter().any(|(_, p)| p == path));
        let visibility = Visibility::new(config);
        let mut snapshot = SourceSnapshot {
            fetched_ms: now,
            ..Default::default()
        };
        let (found, mut private, mut newest) = (files.len(), 0usize, None::<QuotaSample>);
        let window = u64::from(config.codex_days).saturating_mul(86_400_000);
        self.cursors
            .retain(|path, _| files.iter().any(|(_, p)| p == path));
        for (modified, path) in files {
            match read_file(
                &path,
                modified,
                config,
                now,
                self.cursors.entry(path.clone()).or_default(),
                self.cache.get(&path).cloned(),
            ) {
                Ok((item, quota, skipped)) => {
                    snapshot.skipped += skipped;
                    self.cache.insert(path.clone(), (item, quota));
                }
                Err(_) => {
                    // A failure of a session already known to be private is not counted.
                    if self
                        .cache
                        .get(&path)
                        .is_none_or(|(item, _)| visibility.allows_item(item))
                    {
                        snapshot.skipped += 1;
                    }
                }
            }
            // Private sessions contribute neither a row nor a quota sample.
            let Some((item, quota)) = self.cache.get(&path) else {
                continue;
            };
            if !visibility.allows_item(item) {
                private += 1;
                continue;
            }
            // The newest record wins across files; files arrive newest first, so ties keep it.
            if let Some(quota) = quota
                && newest
                    .as_ref()
                    .is_none_or(|n| quota.recorded_ms > n.recorded_ms)
            {
                newest = Some(quota.clone());
            }
            // Rows are limited to recently modified sessions; an older file may still hold the
            // newest quota record.
            if now.saturating_sub(modified) <= window {
                snapshot.items.push(item.clone());
            }
        }
        self.quota = match newest {
            Some(sample) => QuotaStatus {
                sample: Some(sample),
                reason: String::new(),
            },
            None if found == 0 => QuotaStatus::unknown(format!(
                "no rollout files started in the last {} days",
                config.codex_lookback_days
            )),
            None => QuotaStatus::unknown(format!(
                "{} newest rollouts read ({private} private), none has rate-limit data",
                found.min(config.codex_limit)
            )),
        };
        Ok(snapshot)
    }
}
fn read_file(
    path: &std::path::Path,
    modified: u64,
    config: &SourcesConfig,
    now: u64,
    cursor: &mut crate::runs::Cursor,
    cached: Option<(FleetItem, Option<QuotaSample>)>,
) -> Result<(FleetItem, Option<QuotaSample>, u32), SourceError> {
    let batch = cursor.read_codex(path)?;
    let mut cached = if batch.reset { None } else { cached };
    let mut quota = cached.as_ref().and_then(|(_, q)| q.clone());
    let mut skipped = batch.skipped;
    for value in batch.records {
        if value["type"] == "session_meta" {
            let meta: MetaLine = serde_json::from_value(value)
                .map_err(|_| SourceError::Decode("session metadata"))?;
            if meta.kind != "session_meta" || meta.payload.id.is_empty() {
                return Err(SourceError::Decode("session metadata"));
            }
            let mut item = util::row(
                format!("codex:{}", meta.payload.id),
                SourceKind::Codex,
                std::path::Path::new(&meta.payload.cwd)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&meta.payload.cwd)
                    .into(),
            );
            item.detail = util::line(&format!(
                "{} {}",
                meta.payload.id.chars().take(8).collect::<String>(),
                meta.payload.model_provider
            ));
            item.origin = Origin {
                project: nonempty(&meta.payload.cwd),
                session: nonempty(&meta.payload.id),
                ..Default::default()
            };
            cached = Some((item, quota.clone()));
        } else {
            match sample(&value, modified) {
                Some(found) => quota = Some(found),
                None => skipped += 1,
            }
        }
    }
    let (mut item, _) = cached.ok_or(SourceError::Decode("session metadata"))?;
    item.updated_ms = modified;
    item.state = if now.saturating_sub(modified) <= config.codex_active_secs.saturating_mul(1000) {
        ItemState::Running
    } else {
        ItemState::Idle
    };
    Ok((item, quota, skipped))
}
