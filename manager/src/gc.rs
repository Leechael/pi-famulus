//! Retention (§3.2): for sessions that are gone, and for finished tasks.
//!
//! A pi session's work leaves the listings (`ls`, `sessions`) as soon as the
//! session disconnects. Its files (task records and output, agent records and
//! transcripts, events.jsonl) stay on disk for `goneSessionRetention` (default
//! 24h) so `show`, `agent` and `events` still work for a post-mortem or after
//! `pi --resume`; then the daemon deletes `sessions/<sid>/` and forgets the
//! session's tasks. Sessions that are connected, or still own a running task
//! or a live process group, are never swept.
//!
//! Within any session, connected or not, a finished task's files (record,
//! output, stderr) are deleted `finishedTaskRetention` (default 24h) after
//! it ended, so a pi session left open for days does not keep every
//! command's output. A task whose process group still lingers is kept.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Default retention for a gone session's files (sessions with tasks/agents).
pub const DEFAULT_RETENTION_MS: u64 = 24 * 3_600_000;
/// Default retention for an empty gone session (no tasks/agents — only events.jsonl).
pub const DEFAULT_EMPTY_RETENTION_MS: u64 = 5 * 60_000;
/// Default retention for a finished task's files.
pub const DEFAULT_TASK_RETENTION_MS: u64 = 24 * 3_600_000;
/// Default retention for a parked hosted agent's control record (`agents/<id>.json`).
pub const DEFAULT_PARKED_AGENT_RETENTION_MS: u64 = 24 * 3_600_000;
/// Default retention for finished session agent records & transcripts (`sessions/<sid>/agents/`).
pub const DEFAULT_FINISHED_AGENT_RETENTION_MS: u64 = 24 * 3_600_000;
/// Default retention for cold subagent Pi session JSONL archives (`agents/sessions/`),
/// kept ~2 months (60 days) by default for plugin debugging, decoupled from hot FIFO RAM.
pub const DEFAULT_SUBAGENT_SESSION_RETENTION_MS: u64 = 60 * 86_400_000;
/// Hard FIFO cardinality caps (oldest-first eviction beyond cap, never touching live/kept items).
pub const MAX_EMPTY_SESSIONS: usize = 256;
pub const MAX_RETAINED_SESSIONS: usize = 2_000;
pub const MAX_PARKED_AGENTS: usize = 256;
pub const MAX_PARKED_AGENTS_PER_SESSION: usize = 64;
pub const MAX_FINISHED_AGENTS_PER_SESSION: usize = 200;
pub const MAX_FINISHED_AGENTS_GLOBAL: usize = 1_000;
// deferred: enforcing the finished-task caps (per session and global) at task exit; only the GC tick applies them | impact: records and output files can exceed the caps until the next tick | trigger: a burst of short tasks that grows memory or disk noticeably within one GC interval
pub const MAX_FINISHED_TASKS_PER_SESSION: usize = 500;
pub const MAX_FINISHED_TASKS_GLOBAL: usize = 2_000;
/// Sweep cadence bounds: short retentions are honoured within a second,
/// long ones are checked at least hourly; fast empty-session sweeps run at least
/// every 60s.
const MIN_INTERVAL_MS: u64 = 1_000;
const MAX_INTERVAL_MS: u64 = 3_600_000;
pub const FAST_SWEEP_INTERVAL_MS: u64 = 60_000;

/// `goneSessionRetention` from `<home>/config.json` ("24h", "30m", "0s"…).
/// Absent or unreadable config means the default; an invalid value is an
/// error so the caller can log it (and `doctor` can flag it).
pub fn retention_ms(home: &Path) -> Result<u64, String> {
    config_duration(home, "goneSessionRetention", DEFAULT_RETENTION_MS)
}

// deferred: scaling the per-agent (parked, finished) and empty-session retentions with a user-configured `goneSessionRetention`; a longer one raises none of them, a shorter one only caps the empty tier | impact: a user who keeps gone sessions for days still loses parked children after 24h and empty sessions after 5m unless each key is set | trigger: a report of history gone sooner than the configured retention
/// `emptySessionRetention` from `<home>/config.json` (default 5m).
/// Always clamped to at most `gone_retention` so setting `goneSessionRetention: "0s"`
/// sweeps empty sessions immediately too.
pub fn empty_retention_ms(home: &Path, gone_retention: u64) -> Result<u64, String> {
    Ok(
        config_duration(home, "emptySessionRetention", DEFAULT_EMPTY_RETENTION_MS)?
            .min(gone_retention),
    )
}

/// `finishedTaskRetention` from `<home>/config.json`, like [`retention_ms`].
pub fn task_retention_ms(home: &Path) -> Result<u64, String> {
    config_duration(home, "finishedTaskRetention", DEFAULT_TASK_RETENTION_MS)
}

/// `parkedAgentRetention` from `<home>/config.json` (default 24h).
pub fn parked_agent_retention_ms(home: &Path) -> Result<u64, String> {
    config_duration(
        home,
        "parkedAgentRetention",
        DEFAULT_PARKED_AGENT_RETENTION_MS,
    )
}

/// `finishedAgentRetention` from `<home>/config.json` (default 24h).
pub fn finished_agent_retention_ms(home: &Path) -> Result<u64, String> {
    config_duration(
        home,
        "finishedAgentRetention",
        DEFAULT_FINISHED_AGENT_RETENTION_MS,
    )
}

/// `subagentSessionRetention` from `<home>/config.json` (default 60d / ~2 months).
/// Governs cold subagent Pi session JSONL files under `<home>/agents/sessions/`.
pub fn subagent_session_retention_ms(home: &Path) -> Result<u64, String> {
    config_duration(
        home,
        "subagentSessionRetention",
        DEFAULT_SUBAGENT_SESSION_RETENTION_MS,
    )
}

fn config_duration(home: &Path, key: &str, default: u64) -> Result<u64, String> {
    let raw = match fs::read(home.join("config.json")) {
        Ok(b) => b,
        Err(_) => return Ok(default),
    };
    let v: serde_json::Value = match serde_json::from_slice(&raw) {
        Ok(v) => v,
        Err(_) => return Ok(default), // doctor reports the parse error
    };
    match v.get(key) {
        None | Some(serde_json::Value::Null) => Ok(default),
        Some(serde_json::Value::String(s)) => {
            crate::fmt::parse_duration(s).map_err(|e| format!("{key}: {e}"))
        }
        Some(other) => Err(format!(
            "{key} must be a duration string such as \"24h\", got {other}"
        )),
    }
}

/// How many ids a sweep names individually in manager.log before falling
/// back to just a count of the rest. One sweep after a long gap removed
/// 1,121 tasks, all on one line.
pub const LOG_IDS: usize = 10;

/// The first [`LOG_IDS`] ids, then `(+N more)`.
pub fn log_ids(ids: &[String]) -> String {
    let shown = ids[..ids.len().min(LOG_IDS)].join(" ");
    match ids.len().saturating_sub(LOG_IDS) {
        0 => shown,
        more => format!("{shown} (+{more} more)"),
    }
}

pub fn interval_ms(retention_ms: u64) -> u64 {
    retention_ms.clamp(MIN_INTERVAL_MS, MAX_INTERVAL_MS)
}

/// Newest mtime under a session directory (two levels: files and
/// tasks/ / agents/ contents), in epoch ms.
fn last_activity_ms(dir: &Path) -> u64 {
    fn mtime_ms(p: &Path) -> u64 {
        fs::metadata(p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
    let mut newest = mtime_ms(dir);
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries.flatten() {
            let p = e.path();
            newest = newest.max(mtime_ms(&p));
            if p.is_dir() {
                if let Ok(inner) = fs::read_dir(&p) {
                    for f in inner.flatten() {
                        newest = newest.max(mtime_ms(&f.path()));
                    }
                }
            }
        }
    }
    newest
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as u64
}

/// True if a session directory has at least one file under `tasks/` or `agents/`.
pub fn session_dir_has_artifacts(dir: &Path) -> bool {
    for sub in ["tasks", "agents"] {
        let p = dir.join(sub);
        if let Ok(mut rd) = fs::read_dir(&p) {
            if rd.next().is_some() {
                return true;
            }
        }
    }
    false
}

/// A gone session directory the scan found removable. Nothing is deleted
/// until the daemon commits it under its state lock (see [`empty_trash`]).
pub struct Candidate {
    pub sid: String,
    pub path: PathBuf,
}

/// Where committed session directories are renamed to. Deliberately outside
/// `sessions/`, which `inspect`, `top` and the GC walk.
pub fn trash_dir(home: &Path) -> PathBuf {
    home.join("trash")
}

/// Delete everything in the trash, including what an earlier daemon left.
pub fn empty_trash(home: &Path) {
    let Ok(entries) = fs::read_dir(trash_dir(home)) else {
        return;
    };
    for e in entries.flatten() {
        let _ = fs::remove_dir_all(e.path());
    }
}

// deferred: looking for subagent records that still owe a completion wake (`wake_due`) before a session directory becomes removable, past retention or over a cap | impact: that wake and its result tail are lost with the directory | trigger: a report of a subagent completion that never woke its session
/// Tiered session GC, scan only:
/// - Empty gone sessions (no `tasks/` or `agents/` files) expire after
///   `empty_retention_ms` AND are capped at `max_empty` (oldest-first).
/// - Artifact-bearing gone sessions expire after `retention_ms` AND are capped
///   at `max_retained` (oldest-first).
///
/// Sessions in `keep` (connected, or owning running/lingering work) are never
/// candidates.
pub fn scan_tiered(
    home: &Path,
    keep: &HashSet<String>,
    retention_ms: u64,
    empty_retention_ms: u64,
) -> Vec<Candidate> {
    scan_tiered_at(
        home,
        keep,
        retention_ms,
        empty_retention_ms,
        MAX_RETAINED_SESSIONS,
        MAX_EMPTY_SESSIONS,
        now_ms(),
    )
}

pub fn scan_tiered_at(
    home: &Path,
    keep: &HashSet<String>,
    retention_ms: u64,
    empty_retention_ms: u64,
    max_retained: usize,
    max_empty: usize,
    now: u64,
) -> Vec<Candidate> {
    let mut found = Vec::new();
    let Ok(dirs) = fs::read_dir(home.join("sessions")) else {
        return found;
    };
    let mut kept_empty: Vec<(u64, String, std::path::PathBuf)> = Vec::new();
    let mut kept_artifacts: Vec<(u64, String, std::path::PathBuf)> = Vec::new();
    for d in dirs.flatten() {
        if !d.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let sid = d.file_name().to_string_lossy().into_owned();
        if keep.contains(&sid) {
            continue;
        }
        let path = d.path();
        let has_artifacts = session_dir_has_artifacts(&path);
        let ttl = if has_artifacts {
            retention_ms
        } else {
            empty_retention_ms
        };
        let last = last_activity_ms(&path);
        if now.saturating_sub(last) >= ttl {
            found.push(Candidate { sid, path });
            continue;
        }
        if has_artifacts {
            kept_artifacts.push((last, sid, path));
        } else {
            kept_empty.push((last, sid, path));
        }
    }
    // Enforce cardinality caps oldest-first so burst workloads cannot blow disk/RAM.
    if kept_empty.len() > max_empty {
        kept_empty.sort_by_key(|(ts, _, _)| *ts);
        let excess = kept_empty.len() - max_empty;
        for (_, sid, path) in kept_empty.into_iter().take(excess) {
            found.push(Candidate { sid, path });
        }
    }
    if kept_artifacts.len() > max_retained {
        kept_artifacts.sort_by_key(|(ts, _, _)| *ts);
        let excess = kept_artifacts.len() - max_retained;
        for (_, sid, path) in kept_artifacts.into_iter().take(excess) {
            found.push(Candidate { sid, path });
        }
    }
    found.sort_by(|a, b| a.sid.cmp(&b.sid));
    found
}

/// Youngest age at which a prompt without a record counts as orphaned: the
/// extension writes the prompt before `agent_spawn`, and the record appears only
/// after pi answers the handshake. Comfortably longer than that.
const ORPHAN_PROMPT_GRACE_MS: u64 = 10 * 60 * 1000;

/// How far a file's mtime may lag the clock (coarse kernel file times), with
/// room to spare.
const MTIME_SLACK_MS: u64 = 2_000;

/// A parked agent as the caps see it.
pub struct ParkedStamp {
    pub idle_since: u64,
    pub child_id: String,
    /// `None` for a record that cannot be read: only the global cap applies.
    pub parent: Option<String>,
    /// Stays whatever the caps say, but counts toward them.
    pub held: bool,
}

/// The one selection behind the parked caps, for memory and disk alike: the
/// ids to remove, oldest `idle_since` first, taking each parent down to
/// `max_per_parent` and then all down to `max_total`.
pub fn over_parked_caps(
    mut records: Vec<ParkedStamp>,
    max_per_parent: usize,
    max_total: usize,
) -> Vec<String> {
    records.sort_by(|a, b| {
        (a.idle_since, &a.child_id, &a.parent).cmp(&(b.idle_since, &b.child_id, &b.parent))
    });
    let mut per_parent: HashMap<String, usize> = HashMap::new();
    for parent in records.iter().filter_map(|r| r.parent.as_ref()) {
        *per_parent.entry(parent.clone()).or_default() += 1;
    }
    let mut over: Vec<String> = Vec::new();
    records.retain(|r| {
        let Some(count) = r.parent.as_ref().and_then(|p| per_parent.get_mut(p)) else {
            return true;
        };
        let evict = *count > max_per_parent && !r.held;
        if evict {
            *count -= 1;
            over.push(r.child_id.clone());
        }
        !evict
    });
    let excess = records.len().saturating_sub(max_total);
    over.extend(
        records
            .into_iter()
            .filter(|r| !r.held)
            .take(excess)
            .map(|r| r.child_id),
    );
    over
}

/// What GC reads of a control record on disk.
#[derive(Default, serde::Deserialize)]
struct RecordStamp {
    idle_since: Option<u64>,
    parent_session: Option<String>,
    #[serde(default)]
    claimed: bool,
    driver: Option<String>,
}

/// Sweep `<home>/agents/*.json` files: those not in `keep_ids` older than
/// `retention_ms`, then whatever [`over_parked_caps`] selects among all records
/// on disk, loaded or not. A record's age is its persisted `idle_since`, else
/// its mtime. Records in `keep_ids` stay. `now` is when `keep_ids` was taken:
/// neither rule removes a record written since. Without `claims_saved` a
/// record carrying a user's claim is the only copy of it, and stays. Returns
/// the removed child IDs.
pub fn sweep_agents_disk_at(
    home: &Path,
    keep_ids: &HashSet<String>,
    retention_ms: u64,
    max_per_parent: usize,
    max_parked: usize,
    now: u64,
    claims_saved: bool,
) -> Vec<String> {
    let mut removed = Vec::new();
    let Ok(rd) = fs::read_dir(home.join("agents")) else {
        return removed;
    };
    let mut records = Vec::new();
    let mut paths: HashMap<String, PathBuf> = HashMap::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem.starts_with('.') {
            continue;
        }
        let mtime = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let stamp: RecordStamp = fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let idle_since = stamp.idle_since.unwrap_or(mtime);
        // Before retention: a child spawned during this sweep is not in
        // `keep_ids` yet, and its record is as old as its `idle_since` says.
        let claim = stamp.claimed || stamp.driver.as_deref() == Some("external");
        let held = keep_ids.contains(stem)
            || mtime.saturating_add(MTIME_SLACK_MS) > now
            || (claim && !claims_saved);
        if !held && idle_since > 0 && now.saturating_sub(idle_since) >= retention_ms {
            if fs::remove_file(&path).is_ok() {
                removed.push(stem.to_string());
            }
            continue;
        }
        records.push(ParkedStamp {
            idle_since,
            child_id: stem.to_string(),
            parent: stamp.parent_session,
            held,
        });
        paths.insert(stem.to_string(), path);
    }
    for id in over_parked_caps(records, max_per_parent, max_parked) {
        if paths.get(&id).is_some_and(|p| fs::remove_file(p).is_ok()) {
            removed.push(id);
        }
    }
    // Remove prompt files matching removed agents, plus any orphaned prompt
    // files whose `<child_id>.json` no longer exists and that are past
    // `ORPHAN_PROMPT_GRACE_MS`.
    let prompts_dir = home.join("agents").join("prompts");
    for id in &removed {
        let _ = fs::remove_file(prompts_dir.join(format!("{id}.md")));
    }
    if let Ok(prd) = fs::read_dir(&prompts_dir) {
        let agents_dir = home.join("agents");
        for entry in prd.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let old = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .is_some_and(|d| {
                    now.saturating_sub(d.as_millis() as u64) >= ORPHAN_PROMPT_GRACE_MS
                });
            if old && !keep_ids.contains(stem) && !agents_dir.join(format!("{stem}.json")).exists()
            {
                let _ = fs::remove_file(&path);
            }
        }
    }
    removed.sort();
    removed
}

/// Sweep finished session agent inspection records & compact transcripts under
/// `<home>/sessions/*/agents/<ch_id>.{json,jsonl}` using both TTL and
/// per-session + global FIFO caps. Protects `pending`/`running` agents,
/// currently `warm` hosted agents, and records with `wake_due == true`.
pub fn sweep_session_agents(
    home: &Path,
    warm_ids: &HashSet<String>,
    retention_ms: u64,
) -> Vec<String> {
    sweep_session_agents_at(
        home,
        warm_ids,
        retention_ms,
        MAX_FINISHED_AGENTS_PER_SESSION,
        MAX_FINISHED_AGENTS_GLOBAL,
        now_ms(),
    )
}

pub fn sweep_session_agents_at(
    home: &Path,
    warm_ids: &HashSet<String>,
    retention_ms: u64,
    per_session_cap: usize,
    global_cap: usize,
    now: u64,
) -> Vec<String> {
    let mut removed = Vec::new();
    let Ok(sessions) = fs::read_dir(home.join("sessions")) else {
        return removed;
    };
    let mut per_session: HashMap<String, Vec<(u64, String, std::path::PathBuf)>> = HashMap::new();
    for s in sessions.flatten() {
        let agents_dir = s.path().join("agents");
        let Ok(files) = fs::read_dir(&agents_dir) else {
            continue;
        };
        let sid = s.file_name().to_string_lossy().into_owned();
        for f in files.flatten() {
            let path = f.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(bytes) = fs::read(&path) else { continue };
            let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
                continue;
            };
            let status = v.get("status").and_then(|x| x.as_str()).unwrap_or("");
            if !matches!(status, "completed" | "failed" | "interrupted") {
                continue;
            }
            if v.get("wake_due").and_then(|x| x.as_bool()) == Some(true) {
                continue;
            }
            let child_id = v
                .get("child_id")
                .and_then(|x| x.as_str())
                .map(str::to_string)
                .or_else(|| {
                    path.file_stem()
                        .and_then(|x| x.to_str())
                        .map(str::to_string)
                })
                .unwrap_or_default();
            if child_id.is_empty() || warm_ids.contains(&child_id) {
                continue;
            }
            let ts = v
                .get("ended_at")
                .and_then(|x| x.as_u64())
                .or_else(|| v.get("started_at").and_then(|x| x.as_u64()))
                .unwrap_or_else(|| last_activity_ms(&path));
            if now.saturating_sub(ts) >= retention_ms {
                if remove_session_agent_files(&path) {
                    removed.push(child_id);
                }
            } else {
                per_session
                    .entry(sid.clone())
                    .or_default()
                    .push((ts, child_id, path));
            }
        }
    }
    // Per-session FIFO cap first, then global FIFO cap.
    let mut survivors: Vec<(u64, String, std::path::PathBuf)> = Vec::new();
    for (_, mut list) in per_session {
        if list.len() > per_session_cap {
            list.sort_by_key(|(ts, _, _)| *ts);
            let excess = list.len() - per_session_cap;
            for (_, id, path) in list.drain(..excess) {
                if remove_session_agent_files(&path) {
                    removed.push(id);
                }
            }
        }
        survivors.extend(list);
    }
    if survivors.len() > global_cap {
        survivors.sort_by_key(|(ts, _, _)| *ts);
        let excess = survivors.len() - global_cap;
        for (_, id, path) in survivors.into_iter().take(excess) {
            if remove_session_agent_files(&path) {
                removed.push(id);
            }
        }
    }
    removed.sort();
    removed
}

fn remove_session_agent_files(json_path: &Path) -> bool {
    let transcript = json_path.with_extension("jsonl");
    let _ = fs::remove_file(&transcript);
    fs::remove_file(json_path).is_ok()
}

// deferred: a count or byte cap on the subagent session archive, which has only a time limit (60d by default; owner 2026-12-28: watch it on the /famulus Storage page first) | impact: heavy subagent use can fill the disk within the retention | trigger: the Storage page shows the archive growing past what is acceptable
/// Sweep expired cold subagent Pi session JSONL archives under
/// `<home>/agents/sessions/` older than `retention_ms` (default 60d / 2 months).
/// Never touches files listed in `keep_files` (currently warm/open/claimed).
pub fn sweep_subagent_sessions(
    home: &Path,
    keep_files: &HashSet<String>,
    retention_ms: u64,
) -> usize {
    sweep_subagent_sessions_at(home, keep_files, retention_ms, now_ms())
}

pub fn sweep_subagent_sessions_at(
    home: &Path,
    keep_files: &HashSet<String>,
    retention_ms: u64,
    now: u64,
) -> usize {
    let root = home.join("agents").join("sessions");
    let Ok(rd) = fs::read_dir(&root) else {
        return 0;
    };
    let mut removed = 0usize;
    let mut visit_file = |path: &Path| {
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            return;
        }
        let real = crate::hosted::canonical(path);
        if keep_files.contains(path.to_string_lossy().as_ref())
            || keep_files.contains(real.to_string_lossy().as_ref())
        {
            return;
        }
        let mtime = fs::metadata(path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        if mtime > 0 && now.saturating_sub(mtime) >= retention_ms && fs::remove_file(path).is_ok() {
            removed += 1;
        }
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Ok(inner) = fs::read_dir(&path) {
                for f in inner.flatten() {
                    visit_file(&f.path());
                }
            }
            let _ = fs::remove_dir(&path); // only succeeds when empty
        } else {
            visit_file(&path);
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_ids_names_the_first_few_and_counts_the_rest() {
        let ids: Vec<String> = (1..=12).map(|i| format!("sh_{i}")).collect();
        assert_eq!(log_ids(&ids[..3]), "sh_1 sh_2 sh_3");
        assert_eq!(log_ids(&ids[..LOG_IDS]), ids[..LOG_IDS].join(" "));
        assert_eq!(
            log_ids(&ids),
            format!("{} (+2 more)", ids[..LOG_IDS].join(" "))
        );
    }

    fn home(tag: &str) -> std::path::PathBuf {
        let h = std::env::temp_dir().join(format!("pi-famulus-gc-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&h);
        fs::create_dir_all(h.join("sessions")).unwrap();
        h
    }

    fn session(h: &Path, sid: &str) {
        let d = h.join("sessions").join(sid);
        fs::create_dir_all(d.join("tasks")).unwrap();
        fs::write(d.join("tasks").join("sh_1.json"), "{}").unwrap();
        fs::write(d.join("events.jsonl"), "").unwrap();
    }

    fn remove(found: Vec<Candidate>) -> Vec<String> {
        found
            .into_iter()
            .filter(|c| fs::remove_dir_all(&c.path).is_ok())
            .map(|c| c.sid)
            .collect()
    }

    fn sweep_tiered_at(
        h: &Path,
        keep: &HashSet<String>,
        retention_ms: u64,
        empty_retention_ms: u64,
        max_retained: usize,
        max_empty: usize,
        now: u64,
    ) -> Vec<String> {
        remove(scan_tiered_at(
            h,
            keep,
            retention_ms,
            empty_retention_ms,
            max_retained,
            max_empty,
            now,
        ))
    }

    fn sweep_at(h: &Path, keep: &HashSet<String>, retention_ms: u64, now: u64) -> Vec<String> {
        let cap = MAX_RETAINED_SESSIONS;
        sweep_tiered_at(h, keep, retention_ms, retention_ms, cap, cap, now)
    }

    #[test]
    fn sweeps_only_expired_sessions_outside_keep() {
        let h = home("sweep");
        session(&h, "gone-old");
        session(&h, "gone-fresh");
        session(&h, "connected");
        let keep: HashSet<String> = ["connected".to_string()].into();
        let now = now_ms();
        // Nothing is older than an hour yet.
        assert!(sweep_at(&h, &keep, 3_600_000, now).is_empty());
        // Two hours later both gone sessions expired; the kept one survives.
        let removed = sweep_at(&h, &keep, 3_600_000, now + 7_200_000);
        assert_eq!(removed, ["gone-fresh", "gone-old"]);
        assert!(h.join("sessions/connected").exists());
        assert!(!h.join("sessions/gone-old").exists());
        fs::remove_dir_all(&h).ok();
    }

    #[test]
    fn recent_activity_deep_in_the_dir_keeps_a_session() {
        let h = home("activity");
        session(&h, "s");
        let now = now_ms();
        // The dir itself looks old only if nothing inside was touched: a fresh
        // task file keeps it within a one-minute retention.
        assert!(sweep_at(&h, &HashSet::new(), 60_000, now).is_empty());
        assert_eq!(sweep_at(&h, &HashSet::new(), 60_000, now + 120_000), ["s"]);
        fs::remove_dir_all(&h).ok();
    }

    #[test]
    fn retention_config() {
        let h = home("config");
        assert_eq!(retention_ms(&h), Ok(DEFAULT_RETENTION_MS));
        fs::write(h.join("config.json"), r#"{"goneSessionRetention":"30m"}"#).unwrap();
        assert_eq!(retention_ms(&h), Ok(1_800_000));
        fs::write(h.join("config.json"), r#"{"goneSessionRetention":"0s"}"#).unwrap();
        assert_eq!(retention_ms(&h), Ok(0));
        fs::write(h.join("config.json"), r#"{"goneSessionRetention":"soon"}"#).unwrap();
        assert!(retention_ms(&h).is_err());
        fs::write(h.join("config.json"), r#"{"goneSessionRetention":5}"#).unwrap();
        assert!(retention_ms(&h).is_err());
        assert_eq!(interval_ms(0), 1_000);
        assert_eq!(interval_ms(DEFAULT_RETENTION_MS), 3_600_000);
        fs::remove_dir_all(&h).ok();
    }

    #[test]
    fn tiered_sweep_expires_empty_sessions_faster_and_enforces_caps() {
        let h = home("tiered");
        session(&h, "with-task");
        // Empty sessions (events.jsonl only, no tasks/ or agents/)
        for sid in ["empty-1", "empty-2", "empty-3", "empty-4"] {
            let d = h.join("sessions").join(sid);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("events.jsonl"), "{}\n").unwrap();
        }
        let keep: HashSet<String> = ["empty-4".to_string()].into();
        let now = now_ms();
        // Before 5m TTL, cap=1 evicts 2 of the 3 non-kept empty sessions while keeping with-task & empty-4.
        let removed_cap = sweep_tiered_at(&h, &keep, 86_400_000, 300_000, 100, 1, now);
        assert_eq!(
            removed_cap.len(),
            2,
            "excess empty sessions capped: {removed_cap:?}"
        );
        assert!(h.join("sessions/with-task").exists());
        assert!(h.join("sessions/empty-4").exists());
        // After 10m (> 5m empty TTL, < 24h artifact TTL), remaining non-kept empty session expires; with-task survives.
        let removed_ttl = sweep_tiered_at(&h, &keep, 86_400_000, 300_000, 100, 100, now + 600_000);
        assert_eq!(
            removed_ttl.len(),
            1,
            "remaining empty session expired: {removed_ttl:?}"
        );
        assert!(h.join("sessions/with-task").exists());
        assert!(h.join("sessions/empty-4").exists());
        fs::remove_dir_all(&h).ok();
    }

    #[test]
    fn sweep_agents_disk_respects_keep_ttl_and_cap() {
        let h = home("agents-gc");
        let dir = h.join("agents");
        fs::create_dir_all(&dir).unwrap();
        for id in ["ch_a", "ch_b", "ch_c", "ch_keep"] {
            fs::write(dir.join(format!("{id}.json")), "{}").unwrap();
        }
        let keep: HashSet<String> = ["ch_keep".to_string()].into();
        let now = now_ms();
        // Cap=1 evicts 2 of the 3 non-kept agent files while preserving ch_keep.
        // The kept record counts against the cap; the others are past the slack.
        let removed_cap = sweep_agents_disk_at(&h, &keep, 86_400_000, 10, 2, now + 5_000, true);
        assert_eq!(removed_cap.len(), 2, "{removed_cap:?}");
        assert!(dir.join("ch_keep.json").exists());
        // Past retention, the last non-kept agent file is swept too.
        let removed_ttl = sweep_agents_disk_at(&h, &keep, 60_000, 10, 10, now + 120_000, true);
        assert_eq!(removed_ttl.len(), 1, "{removed_ttl:?}");
        assert!(dir.join("ch_keep.json").exists());
        fs::remove_dir_all(&h).ok();
    }

    /// A child spawned during the sweep is not in `keep_ids` yet; even a zero
    /// retention must leave what was just written for it.
    #[test]
    fn sweep_agents_disk_leaves_a_just_written_record_at_zero_retention() {
        let h = home("agents-just-written");
        let prompts = h.join("agents").join("prompts");
        fs::create_dir_all(&prompts).unwrap();
        let now = now_ms();
        fs::write(h.join("agents/ch_new.json"), "{}").unwrap();
        fs::write(prompts.join("ch_new.md"), "sys").unwrap();
        fs::write(h.join("agents/ch_old.json"), "{}").unwrap();
        fs::File::options()
            .write(true)
            .open(h.join("agents/ch_old.json"))
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(60))
            .unwrap();
        let removed = sweep_agents_disk_at(&h, &HashSet::new(), 0, 10, 10, now, true);
        assert_eq!(removed, ["ch_old"]);
        assert!(h.join("agents/ch_new.json").exists());
        assert!(prompts.join("ch_new.md").exists());
        fs::remove_dir_all(&h).ok();
    }

    #[test]
    fn sweep_agents_disk_leaves_a_fresh_orphan_prompt_to_its_spawn() {
        let h = home("agents-fresh-prompt");
        let prompts = h.join("agents").join("prompts");
        fs::create_dir_all(&prompts).unwrap();
        // The prompt is written before `agent_spawn` persists the record.
        fs::write(prompts.join("ch_spawning.md"), "sys").unwrap();
        let none = HashSet::new();
        sweep_agents_disk_at(&h, &none, 0, 10, 10, now_ms(), true);
        assert!(prompts.join("ch_spawning.md").exists());
        sweep_agents_disk_at(&h, &none, 0, 10, 10, now_ms() + 3_600_000, true);
        assert!(!prompts.join("ch_spawning.md").exists());
        fs::remove_dir_all(&h).ok();
    }

    #[test]
    fn sweep_agents_disk_cleans_prompts_and_orphans() {
        let h = home("agents-prompts");
        let dir = h.join("agents");
        let prompts = dir.join("prompts");
        fs::create_dir_all(&prompts).unwrap();
        fs::write(dir.join("ch_old.json"), "{}").unwrap();
        fs::write(prompts.join("ch_old.md"), "sys").unwrap();
        fs::write(prompts.join("ch_orphan.md"), "sys").unwrap();
        fs::write(dir.join("ch_keep.json"), "{}").unwrap();
        fs::write(prompts.join("ch_keep.md"), "sys").unwrap();
        let keep: HashSet<String> = ["ch_keep".to_string()].into();
        let later = now_ms() + ORPHAN_PROMPT_GRACE_MS + 1_000;
        let removed = sweep_agents_disk_at(&h, &keep, 0, 10, 10, later, true);
        assert_eq!(removed, ["ch_old"]);
        assert!(!prompts.join("ch_old.md").exists());
        assert!(!prompts.join("ch_orphan.md").exists());
        assert!(prompts.join("ch_keep.md").exists());
        fs::remove_dir_all(&h).ok();
    }

    #[test]
    fn sweep_session_agents_protects_live_warm_wake_due_and_enforces_fifo() {
        let h = home("sess-agents-gc");
        let adir = h.join("sessions/s1/agents");
        fs::create_dir_all(&adir).unwrap();
        let write_rec = |id: &str, status: &str, ended_at: u64, wake_due: bool| {
            let v = serde_json::json!({
                "v": 1, "kind": "agent", "child_id": id, "session_id": "s1",
                "status": status, "started_at": ended_at.saturating_sub(10),
                "ended_at": ended_at, "wake_due": wake_due
            });
            fs::write(adir.join(format!("{id}.json")), v.to_string()).unwrap();
            fs::write(adir.join(format!("{id}.jsonl")), "{}\n").unwrap();
        };
        let now = 1_000_000;
        write_rec("ch_run", "running", now, false);
        write_rec("ch_warm", "completed", now - 10_000, false);
        write_rec("ch_wake", "completed", now - 10_000, true);
        write_rec("ch_done1", "completed", now - 5_000, false);
        write_rec("ch_done2", "completed", now - 3_000, false);
        write_rec("ch_done3", "completed", now - 1_000, false);

        let warm: HashSet<String> = ["ch_warm".to_string()].into();
        // Per-session cap = 1 keeps only newest finished (ch_done3); live/warm/wake stay.
        let removed = sweep_session_agents_at(&h, &warm, 86_400_000, 1, 10, now);
        assert_eq!(removed, ["ch_done1", "ch_done2"]);
        assert!(!adir.join("ch_done1.json").exists());
        assert!(!adir.join("ch_done1.jsonl").exists());
        assert!(adir.join("ch_done3.json").exists());
        assert!(adir.join("ch_run.json").exists());
        assert!(adir.join("ch_warm.json").exists());
        assert!(adir.join("ch_wake.json").exists());
        fs::remove_dir_all(&h).ok();
    }

    #[test]
    fn sweep_subagent_sessions_defaults_to_60d_and_respects_keep_files() {
        let h = home("subagent-sessions");
        assert_eq!(
            subagent_session_retention_ms(&h),
            Ok(DEFAULT_SUBAGENT_SESSION_RETENTION_MS)
        );
        assert_eq!(DEFAULT_SUBAGENT_SESSION_RETENTION_MS, 60 * 86_400_000);
        fs::write(
            h.join("config.json"),
            r#"{"subagentSessionRetention":"14d"}"#,
        )
        .unwrap();
        assert_eq!(subagent_session_retention_ms(&h), Ok(14 * 86_400_000));

        let sdir = h.join("agents/sessions");
        fs::create_dir_all(&sdir).unwrap();
        let active = sdir.join("2026-12-27_ch_live.jsonl");
        let old = sdir.join("2026-10-01_ch_old.jsonl");
        fs::write(&active, "{}\n").unwrap();
        fs::write(&old, "{}\n").unwrap();

        let keep: HashSet<String> = [active.to_string_lossy().into_owned()].into();
        let now = now_ms();
        // Within 60d: nothing removed.
        assert_eq!(
            sweep_subagent_sessions_at(&h, &keep, DEFAULT_SUBAGENT_SESSION_RETENTION_MS, now),
            0
        );
        // Past 60d: old archive removed, active kept.
        assert_eq!(
            sweep_subagent_sessions_at(
                &h,
                &keep,
                DEFAULT_SUBAGENT_SESSION_RETENTION_MS,
                now + 61 * 86_400_000
            ),
            1
        );
        assert!(active.exists());
        assert!(!old.exists());
        fs::remove_dir_all(&h).ok();
    }
}
