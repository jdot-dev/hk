//! Acknowledged and snoozed attention items, persisted in a small owner-local state file.
//!
//! An acknowledgement hides an item until its `updated_ms` changes (new activity); a snooze
//! hides it until a deadline. The file is read once at start, tolerates being missing or
//! corrupt (the cockpit then starts with no entries), and is replaced atomically on change.
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// Snooze lengths offered by the `z` and `Z` keys, in milliseconds.
pub(crate) const DAY_MS: u64 = 86_400_000;
/// Seven days in milliseconds.
pub(crate) const WEEK_MS: u64 = 7 * DAY_MS;
/// Most undo steps kept in memory.
const UNDO_LIMIT: usize = 64;

/// One item's recorded owner action.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Entry {
    /// Epoch milliseconds of the acknowledgement, if any.
    pub(crate) acked_at: Option<u64>,
    /// Epoch milliseconds until which the item is snoozed, if any.
    pub(crate) snoozed_until: Option<u64>,
    /// The item's `updated_ms` when the action was taken.
    pub(crate) updated_ms: u64,
}

/// Why an attention item is currently hidden.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Hidden {
    /// Acknowledged, with no activity since.
    Acked,
    /// Snoozed for this many more milliseconds.
    Snoozed(u64),
}
impl Hidden {
    /// Short reason shown beside a hidden row: `acked` or `snoozed 6d`.
    pub(crate) fn label(self) -> String {
        match self {
            Self::Acked => "acked".into(),
            Self::Snoozed(left) => format!("snoozed {}", crate::theme::age(left)),
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct FileFormat {
    version: u32,
    items: BTreeMap<String, Entry>,
}

/// In-memory attention state plus the view toggles that belong with it.
#[derive(Debug, Default)]
pub(crate) struct Attention {
    entries: BTreeMap<String, Entry>,
    /// Destination file; `None` (tests, demo snapshots) keeps the state in memory only.
    path: Option<PathBuf>,
    undo: Vec<(String, Option<Entry>)>,
    /// Show acknowledged and snoozed rows, dimmed, on the Needs you screen.
    pub(crate) show_hidden: bool,
    /// The `OLDER` age bucket is expanded.
    pub(crate) older_open: bool,
    seq: u64,
    written: Arc<Mutex<u64>>,
}

/// A pending atomic write of one state snapshot; later snapshots win over earlier ones.
#[derive(Debug)]
pub(crate) struct Save {
    path: PathBuf,
    body: String,
    seq: u64,
    written: Arc<Mutex<u64>>,
}
impl Save {
    /// Write the snapshot unless a newer one has already been written.
    pub(crate) fn run(self) -> Result<(), String> {
        // A poisoned lock only means another writer panicked; the counter is still usable.
        let mut written = self.written.lock().unwrap_or_else(|e| e.into_inner());
        if self.seq <= *written {
            return Ok(());
        }
        write_atomic(&self.path, self.body.as_bytes())
            .map_err(|e| format!("attention state not saved: {e}"))?;
        *written = self.seq;
        Ok(())
    }
}

/// Replace `path` with `bytes` through a synced temporary file in the same directory.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

impl Attention {
    /// Load from `path`; a missing, unreadable or corrupt file yields an empty state.
    pub(crate) fn load(path: &Path) -> Self {
        if path.as_os_str().is_empty() {
            return Self::default();
        }
        let entries = fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<FileFormat>(&bytes).ok())
            .map(|file| file.items)
            .unwrap_or_default();
        Self {
            entries,
            path: Some(path.to_owned()),
            ..Self::default()
        }
    }
    /// Whether the item with this key and activity time is hidden at `now`.
    pub(crate) fn hidden(&self, key: &str, updated_ms: u64, now: u64) -> Option<Hidden> {
        let entry = self.entries.get(key)?;
        if let Some(until) = entry.snoozed_until
            && now < until
        {
            return Some(Hidden::Snoozed(until - now));
        }
        (entry.acked_at.is_some() && entry.updated_ms == updated_ms).then_some(Hidden::Acked)
    }
    /// Acknowledge: hidden until the item's `updated_ms` differs from the one given here.
    pub(crate) fn ack(&mut self, key: &str, updated_ms: u64, now: u64) -> Option<Save> {
        self.set(
            key,
            Entry {
                acked_at: Some(now),
                snoozed_until: None,
                updated_ms,
            },
        )
    }
    /// Snooze: hidden until `now + duration_ms`, whatever the item does meanwhile.
    pub(crate) fn snooze(
        &mut self,
        key: &str,
        updated_ms: u64,
        now: u64,
        duration_ms: u64,
    ) -> Option<Save> {
        self.set(
            key,
            Entry {
                acked_at: None,
                snoozed_until: Some(now.saturating_add(duration_ms)),
                updated_ms,
            },
        )
    }
    fn set(&mut self, key: &str, entry: Entry) -> Option<Save> {
        let previous = self.entries.insert(key.to_owned(), entry);
        self.undo.push((key.to_owned(), previous));
        if self.undo.len() > UNDO_LIMIT {
            self.undo.remove(0);
        }
        self.save()
    }
    /// Revert the most recent ack or snooze; returns its key, or `None` when nothing is left.
    pub(crate) fn undo(&mut self) -> Option<(String, Option<Save>)> {
        let (key, previous) = self.undo.pop()?;
        match previous {
            Some(entry) => self.entries.insert(key.clone(), entry),
            None => self.entries.remove(&key),
        };
        let save = self.save();
        Some((key, save))
    }
    fn save(&mut self) -> Option<Save> {
        let path = self.path.clone()?;
        self.seq += 1;
        let body = serde_json::to_string_pretty(&FileFormat {
            version: 1,
            items: self.entries.clone(),
        })
        .ok()?;
        Some(Save {
            path,
            body,
            seq: self.seq,
            written: self.written.clone(),
        })
    }
}
