//! Supplemental local SQLite observations; they never change HK ledger counts.
use crate::brief::DAY;
use hsk_sources::{
    CommandOutput, CommandRunner, ItemState, RealCommandRunner, SourceError, SourcesConfig,
    kanban::KanbanReader,
};
use hsk_sources::{Origin, Visibility};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs,
    path::Path,
    time::{Duration, Instant},
};

struct ReadonlySqlite(Instant);
impl CommandRunner for ReadonlySqlite {
    fn run(
        &self,
        program: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Result<CommandOutput, SourceError> {
        // The interactive kanban reader may fall back to a Hermes command. A brief stays local.
        if program != "sqlite3" {
            return Err(SourceError::CommandFailed(1));
        }
        let remaining = self
            .0
            .checked_duration_since(Instant::now())
            .ok_or(SourceError::Timeout)?;
        let mut bounded = vec!["-init", "/dev/null", "-nofollow"];
        bounded.extend_from_slice(args);
        RealCommandRunner.run(program, &bounded, timeout.min(remaining))
    }
}
fn text(value: &str) -> String {
    let mut out = String::new();
    for c in value.chars().take(140) {
        match c {
            c if c.is_control() => out.push(' '),
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c if c.is_ascii_punctuation() => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
}
fn is_dir(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}
fn regular(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_file())
}

pub(super) fn append(
    md: &mut String,
    cfg: &SourcesConfig,
    policy: &Visibility,
    enabled: &[String],
    now: i64,
) {
    let runner = ReadonlySqlite(Instant::now() + Duration::from_secs(5));
    if enabled.iter().any(|s| s == "hermes") {
        session_cost(md, cfg, policy, now, &runner);
    }
    if enabled.iter().any(|s| s == "kanban") {
        let mut public = cfg.clone();
        let boards_root = cfg.hermes_home.join("kanban/boards");
        let roots_ok = is_dir(&cfg.hermes_home)
            && is_dir(&cfg.hermes_home.join("kanban"))
            && is_dir(&boards_root);
        public
            .boards
            .retain(|b| policy.allows_board(b) && hsk_sources::kanban::valid_board(b));
        let expected = public.boards.len();
        public.boards.truncate(32);
        public.boards.retain(|b| {
            roots_ok
                && is_dir(&boards_root.join(b))
                && regular(&boards_root.join(b).join("kanban.db"))
        });
        let snap = KanbanReader::default().refresh(&runner, &public, now as u64);
        let mut rows: Vec<_> = snap
            .items
            .iter()
            .filter(|r| {
                policy.allows_item(r) && matches!(r.state, ItemState::NeedsYou | ItemState::Blocked)
            })
            .collect();
        rows.sort_by_key(|r| (r.updated_ms == 0, r.updated_ms, &r.key));
        md.push_str("\n## Current public Kanban attention\n\nThese current card states are separate from the 24-hour HK task counts. Known record times are ordered oldest first.\n\n");
        for r in rows.iter().take(20) {
            let _ = writeln!(
                md,
                "- {} — {}",
                text(&r.title),
                text(r.attention.as_deref().unwrap_or("owner review"))
            );
        }
        if rows.is_empty() {
            md.push_str("No public attention rows observed.\n");
        }
        if rows.len() > 20 {
            let _ = writeln!(md, "{} additional rows omitted.", rows.len() - 20);
        }
        if public.boards.len() != expected || snap.error.is_some() || snap.skipped > 0 {
            md.push_str("Kanban coverage was incomplete.\n");
        }
    }
}
#[derive(Deserialize)]
struct Session {
    id: String,
    profile_name: Option<String>,
    cwd: Option<String>,
    estimated_cost_usd: Option<f64>,
}
fn session_cost(
    md: &mut String,
    cfg: &SourcesConfig,
    policy: &Visibility,
    now: i64,
    runner: &ReadonlySqlite,
) {
    let root = &cfg.hermes_home;
    let mut dirs = vec![("default".to_owned(), root.clone())];
    let mut partial = !is_dir(root);
    let pd = root.join("profiles");
    if !partial && is_dir(&pd) {
        match fs::read_dir(pd) {
            Ok(entries) => {
                for (index, e) in entries.enumerate() {
                    if index >= 256 {
                        partial = true;
                        break;
                    }
                    if let Ok(e) = e
                        && e.file_type().is_ok_and(|m| m.is_dir())
                        && let Some(s) = e.file_name().to_str()
                        && super::safe_id(s)
                    {
                        dirs.push((s.to_owned(), e.path()));
                    }
                }
            }
            Err(_) => partial = true,
        }
    }
    dirs.sort();
    let mut charges = BTreeMap::new();
    let mut valid = 0;
    for (name, dir) in dirs {
        if !policy.allows_profile(&name)
            || hsk_sources::hermes_sessions::profile_excluded(cfg, &name)
            || !is_dir(&dir)
        {
            continue;
        }
        let db = dir.join("state.db");
        if !regular(&db) {
            continue;
        }
        // The recorded estimate is for the session lifetime; restrict both ends to this window.
        let sql = format!(
            "SELECT id, profile_name, cwd, estimated_cost_usd FROM sessions WHERE COALESCE(hidden,0)=0 AND COALESCE(archived,0)=0 AND started_at >= {} AND ended_at <= {} AND ended_at >= started_at ORDER BY ended_at DESC LIMIT 513",
            (now - DAY) as f64 / 1000.,
            now as f64 / 1000.
        );
        let Some(path) = db.to_str() else {
            partial = true;
            continue;
        };
        let Ok(out) = runner.run(
            "sqlite3",
            &["-readonly", "-json", path, &sql],
            Duration::from_secs(2),
        ) else {
            partial = true;
            continue;
        };
        if out.status != 0 {
            partial = true;
            continue;
        }
        valid += 1;
        if out.stdout.is_empty() {
            continue;
        }
        let Ok(mut rows) = serde_json::from_slice::<Vec<Session>>(&out.stdout) else {
            partial = true;
            continue;
        };
        if rows.len() > 512 {
            partial = true;
            rows.truncate(512);
        }
        for row in rows {
            let origin = Origin {
                profile: row.profile_name.clone(),
                scan_profile: Some(name.clone()),
                project: row.cwd,
                session: Some(row.id.clone()),
                ..Default::default()
            };
            if row.id.is_empty() || !policy.allows_origin(&origin) {
                continue;
            }
            let profile = row.profile_name.unwrap_or_else(|| name.clone());
            if hsk_sources::hermes_sessions::profile_excluded(cfg, &profile) {
                continue;
            }
            charges
                .entry((profile, row.id))
                .or_insert(row.estimated_cost_usd.filter(|v| v.is_finite() && *v >= 0.));
        }
    }
    md.push_str("\n## Hermes recorded session estimates\n\nThese USD estimates cover public sessions started and ended inside the window. HK costs are counted separately.\n\n");
    let known: Vec<_> = charges.values().filter_map(|v| *v).collect();
    if known.is_empty() {
        md.push_str("Recorded estimate: unknown.\n");
    } else {
        let sum: f64 = known.iter().sum();
        let _ = writeln!(
            md,
            "Recorded estimate: USD {sum:.6} across {} sessions. Unknown for {} sessions.",
            known.len(),
            charges.len() - known.len()
        );
    }
    if partial || valid == 0 {
        md.push_str("Session-cost coverage was incomplete.\n");
    }
}
