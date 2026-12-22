use crate::{FleetItem, ItemState, SourceError, SourceKind};
use serde_json::Value;
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

pub(crate) fn row(key: String, source: SourceKind, title: String) -> FleetItem {
    FleetItem {
        key,
        source,
        title: line(&title),
        state: ItemState::Unknown,
        detail: String::new(),
        updated_ms: 0,
        attention: None,
        open_hint: None,
        model_evidence: None,
        parent: None,
        origin: Default::default(),
    }
}
pub(crate) fn line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}
pub(crate) fn string(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}
pub(crate) fn timestamp(v: &Value) -> u64 {
    v.as_str()
        .and_then(|s| hsk_hermes::time::iso_to_millis(s).ok())
        .and_then(|n| n.try_into().ok())
        .or_else(|| v.as_u64())
        .unwrap_or(0)
}
pub(crate) fn modified(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}
pub(crate) fn entries(path: &Path) -> Result<Vec<PathBuf>, SourceError> {
    match fs::read_dir(path) {
        Ok(it) => it
            .map(|e| e.map(|e| e.path()).map_err(SourceError::from))
            .collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e.into()),
    }
}
pub(crate) fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
pub(crate) fn json_array(bytes: &[u8]) -> Result<Vec<Value>, SourceError> {
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'['
            && let Some(Ok(Value::Array(v))) = serde_json::Deserializer::from_slice(&bytes[i..])
                .into_iter::<Value>()
                .next()
        {
            return Ok(v);
        }
    }
    Err(SourceError::Decode("JSON array"))
}
pub(crate) fn clip(mut s: String, limit: usize) -> String {
    let mut end = limit.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    s
}
