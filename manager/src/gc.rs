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
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, RwLockReadGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Default retention for a gone session's files (sessions with tasks/agents).
pub const DEFAULT_RETENTION_MS: u64 = 24 * 3_600_000;
/// Default retention for an empty gone session (no tasks/agents — only events.jsonl).
pub const DEFAULT_EMPTY_RETENTION_MS: u64 = 5 * 60_000;
/// Default retention for a finished task's files.
pub const DEFAULT_TASK_RETENTION_MS: u64 = 24 * 3_600_000;
/// Default retention for a parked hosted agent's control record (`agents/<id>.json`).
pub const DEFAULT_PARKED_AGENT_RETENTION_MS: u64 = 24 * 3_600_000;
/// Default retention for finished session agent records & transcripts
/// (`sessions/<sid>/agents/`). The extension trims its own session's; the
/// daemon only validates the key (`doctor`).
pub const DEFAULT_FINISHED_AGENT_RETENTION_MS: u64 = 24 * 3_600_000;
/// Default retention for cold subagent Pi session JSONL archives (`agents/sessions/`),
/// kept ~2 months (60 days) by default for plugin debugging, decoupled from hot FIFO RAM.
pub const DEFAULT_SUBAGENT_SESSION_RETENTION_MS: u64 = 60 * 86_400_000;
/// Hard FIFO cardinality caps (oldest-first eviction beyond cap, never touching live/kept items).
pub const MAX_EMPTY_SESSIONS: usize = 256;
pub const MAX_RETAINED_SESSIONS: usize = 2_000;
pub const MAX_PARKED_AGENTS: usize = 256;
pub const MAX_PARKED_AGENTS_PER_SESSION: usize = 64;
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

/// What `looked` found, `None` for what is not there.
fn if_present<T>(looked: io::Result<T>) -> io::Result<Option<T>> {
    match looked {
        Ok(found) => Ok(Some(found)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Newest mtime under a session directory (two levels: files and
/// tasks/ / agents/ contents), in epoch ms.
fn last_activity_ms(dir: &Path) -> io::Result<u64> {
    let mut newest = 0;
    let mut stamp = |p: &Path| -> io::Result<bool> {
        let Some(meta) = if_present(fs::metadata(p))? else {
            return Ok(false);
        };
        if let Ok(at) = meta.modified()?.duration_since(UNIX_EPOCH) {
            newest = newest.max(at.as_millis() as u64);
        }
        Ok(meta.is_dir())
    };
    stamp(dir)?;
    for e in if_present(fs::read_dir(dir))?.into_iter().flatten() {
        let p = e?.path();
        if stamp(&p)? {
            for f in if_present(fs::read_dir(&p))?.into_iter().flatten() {
                stamp(&f?.path())?;
            }
        }
    }
    Ok(newest)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as u64
}

/// True if a session directory has at least one file under `tasks/` or `agents/`.
fn session_dir_has_artifacts(dir: &Path) -> io::Result<bool> {
    for sub in ["tasks", "agents"] {
        if let Some(mut entries) = if_present(fs::read_dir(dir.join(sub)))? {
            if entries.next().transpose()?.is_some() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

// Here, not `sys::pid_alive`: on Windows that one answers "no" when it cannot
// look, and a guard before a deletion must not act on a doubt.
/// Whether `pid` may still be running: anything but "no such process" is
/// taken to mean it is.
#[cfg(unix)]
fn pid_may_be_alive(pid: u32) -> bool {
    // SAFETY: signal 0 is a pure existence check; it delivers nothing.
    let rc = unsafe { libc::kill(pid as i32, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(windows)]
fn pid_may_be_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_INVALID_PARAMETER};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    const STILL_ACTIVE: u32 = 259;
    // SAFETY: the handle is checked, used for one query and closed.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            // ERROR_INVALID_PARAMETER is OpenProcess for a pid that names no
            // process; access denied and the rest leave the question open.
            return GetLastError() != ERROR_INVALID_PARAMETER;
        }
        let mut code = 0u32;
        let asked = GetExitCodeProcess(process, &mut code);
        CloseHandle(process);
        asked == 0 || code == STILL_ACTIVE
    }
}

/// Whether the pi named in `<session dir>/owner.json` is still running. A
/// session with such a pi may be written to without being connected. A pid
/// that cannot be checked, or a marker that cannot be read, counts as alive;
/// no marker, or one that does not parse, as no owner.
pub fn owner_alive(session_dir: &Path) -> bool {
    read_owner(session_dir).unwrap_or(true)
}

/// [`owner_alive`], with a marker that cannot be read as the error.
fn read_owner(session_dir: &Path) -> io::Result<bool> {
    #[derive(serde::Deserialize)]
    struct Owner {
        pid: u64,
    }
    let owner = if_present(fs::read(session_dir.join("owner.json")))?
        .and_then(|b| serde_json::from_slice::<Owner>(&b).ok());
    Ok(match owner.map(|o| u32::try_from(o.pid)) {
        None => false,
        // 0 and what does not fit a pid_t would probe something else.
        Some(Ok(pid)) if pid > 0 && i32::try_from(pid).is_ok() => pid_may_be_alive(pid),
        Some(_) => true,
    })
}

/// A gone session directory the scan found removable. Nothing is deleted
/// until the daemon commits it under its state lock (see [`empty_trash`]).
pub struct Candidate {
    pub sid: String,
    pub path: PathBuf,
    /// The records the scan answered for.
    agents: AgentsStamp,
}

impl Candidate {
    /// Whether the scan's answer about owed wakes still holds. Looks, and
    /// reads nothing: the daemon asks under its state lock.
    pub(crate) fn records_unchanged(&self) -> bool {
        self.records_unchanged_at(&self.path)
    }

    /// [`Candidate::records_unchanged`] of the directory wherever it now is:
    /// a rename of it moves no mtime under it.
    pub(crate) fn records_unchanged_at(&self, session_dir: &Path) -> bool {
        agents_stamp(session_dir) == Some(self.agents)
    }
}

/// `<session dir>/agents` as one stat finds it. Every extension that writes
/// `wake_due` replaces a record by rename (the daemon writes none), and each
/// rename or unlink moves the directory's mtime. Older extensions rewrote in
/// place, but knew no `wake_due` to add.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AgentsStamp {
    Absent,
    Modified(SystemTime),
}

/// `None`: it cannot be looked at.
fn agents_stamp(session_dir: &Path) -> Option<AgentsStamp> {
    match fs::metadata(session_dir.join("agents")) {
        Ok(meta) => meta.modified().ok().map(AgentsStamp::Modified),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(AgentsStamp::Absent),
        Err(_) => None,
    }
}

/// The stamp, if a write from now on is sure to change it: file times are
/// coarse, so one taken within [`MTIME_SLACK_MS`] of its mtime is not. One
/// further ahead of the clock than that is, as after the clock was set back:
/// the next write stamps the present.
// deferred: telling a clock set back from a file system whose clock runs ahead | impact: with `<home>` on one more than 2s ahead, two writes within one of its coarse file times can go unseen, and a session that owes a wake be removed | trigger: a report of a lost completion wake with `<home>` on a network file system
fn settled_agents_stamp(session_dir: &Path, now: u64) -> Option<AgentsStamp> {
    agents_stamp(session_dir).filter(|stamp| match stamp {
        AgentsStamp::Absent => true,
        AgentsStamp::Modified(at) => at
            .duration_since(UNIX_EPOCH)
            .is_ok_and(|d| (d.as_millis() as u64).abs_diff(now) > MTIME_SLACK_MS),
    })
}

/// What stands between GC and the disk while pis cannot be asked what they
/// have open: during an in-place upgrade's quiesce, and for the grace after
/// one, failed or not. Every removal and move of a session, a session file, a
/// record, a claim or a task's files holds a [`Gate::pass`] over it, so that
/// closing the gate waits out the one under way and stops the next.
///
/// Lock order: the state lock, then the hosted lock, then this. Nothing is
/// locked while a pass is held, and no pass is taken under another.
#[derive(Clone, Default)]
pub(crate) struct Gate(Arc<RwLock<Holds>>);

#[derive(Default)]
pub(crate) struct Holds {
    upgrade: bool,
    reconnect: bool,
}

impl Gate {
    /// `None`: remove and move nothing now.
    pub(crate) fn pass(&self) -> Option<RwLockReadGuard<'_, Holds>> {
        let holds = self.0.read().unwrap();
        (!holds.upgrade && !holds.reconnect).then_some(holds)
    }

    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn hold_for_upgrade(&self, on: bool) {
        self.0.write().unwrap().upgrade = on;
    }

    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn hold_for_reconnect(&self, on: bool) {
        self.0.write().unwrap().reconnect = on;
    }
}

/// Where committed session directories are renamed to. Deliberately outside
/// `sessions/`, which `inspect`, `top` and the GC walk.
pub fn trash_dir(home: &Path) -> PathBuf {
    home.join("trash")
}

/// The name, in the trash, of a session directory that is not to be deleted:
/// one under its removal's last look, or one found written to that could not
/// be put back.
// deferred: returning or deleting a `held-` directory in the trash | impact: one that could not be put back, or whose daemon died between the rename and the last look, stays on disk, and what it held (records, a wake owed) is not seen by its pi until moved back by hand | trigger: a report of such a directory, or of the log line naming one
pub(crate) const HELD_PREFIX: &str = "held-";

/// Delete everything in the trash, including what an earlier daemon left,
/// but for [`HELD_PREFIX`] entries.
// deferred: leaving alone a `trash/` that is itself a link to a directory | impact: a user who links `trash/` to a directory with other files loses them | trigger: a report of files gone from a linked trash
pub fn empty_trash(home: &Path) {
    let Ok(entries) = fs::read_dir(trash_dir(home)) else {
        return;
    };
    for e in entries.flatten() {
        if e.file_name().to_string_lossy().starts_with(HELD_PREFIX) {
            continue;
        }
        let _ = if e.file_type().is_ok_and(|t| t.is_dir()) {
            fs::remove_dir_all(e.path())
        } else {
            fs::remove_file(e.path())
        };
    }
}

#[cfg(test)]
thread_local! {
    /// Agent records this thread has read for [`owes_wake`].
    pub(crate) static RECORD_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Whether a finished agent of the session still owes its parent the
/// completion wake (`docs/decisions/async-rejection-delivery.md`). What does
/// not parse does not; what cannot be read is an error, unless another record
/// owes one.
fn owes_wake(session_dir: &Path) -> io::Result<bool> {
    #[derive(serde::Deserialize)]
    struct Record {
        status: Option<String>,
        #[serde(default)]
        wake_due: bool,
    }
    let Some(entries) = if_present(fs::read_dir(session_dir.join("agents")))? else {
        return Ok(false);
    };
    let mut unread = None;
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        #[cfg(test)]
        RECORD_READS.with(|n| n.set(n.get() + 1));
        match if_present(fs::read(&path)) {
            Ok(bytes) => {
                let record = bytes.and_then(|b| serde_json::from_slice::<Record>(&b).ok());
                if record.is_some_and(|r| {
                    r.wake_due
                        && matches!(
                            r.status.as_deref(),
                            Some("completed" | "failed" | "interrupted")
                        )
                }) {
                    return Ok(true);
                }
            }
            Err(e) => unread = Some(e),
        }
    }
    unread.map_or(Ok(false), Err)
}

/// What one session sweep leaves for the next: each directory's [`owes_wake`]
/// answer, with the records stamp it was read under. A "yes" keeps its session
/// on its own. A "no" only counts it toward the cap: a record can stop being
/// readable without moving the stamp, so a session is chosen for removal on a
/// read of this sweep ([`removal_barred_now`]).
#[derive(Default)]
pub struct ScanCache {
    wakes: HashMap<String, (AgentsStamp, bool)>,
}

impl ScanCache {
    /// [`owes_wake`], reading only when the records may have changed. An error
    /// is not remembered: it may pass without any file changing.
    fn owes_wake(&mut self, session: &Candidate) -> io::Result<bool> {
        if let Some(&(then, owes)) = self.wakes.get(&session.sid) {
            if session.agents == then {
                return Ok(owes);
            }
        }
        self.wakes.remove(&session.sid);
        let owes = owes_wake(&session.path)?;
        self.wakes
            .insert(session.sid.clone(), (session.agents, owes));
        Ok(owes)
    }
}

/// The sessions a sweep kept because it could not look at them.
#[derive(Default)]
struct Unseen {
    count: usize,
    first: Option<(String, io::Error)>,
}

impl Unseen {
    fn keep(&mut self, sid: &str, error: io::Error) {
        self.count += 1;
        self.first.get_or_insert_with(|| (sid.to_string(), error));
    }

    /// One line for the whole sweep.
    fn log(&self, home: &Path) {
        if let Some((sid, error)) = &self.first {
            let count = self.count;
            crate::lifecycle::log_line(
                home,
                &format!("gc: kept {count} session(s) it could not look at, first {sid}: {error}"),
            );
        }
    }
}

/// Tiered session GC, scan only:
/// - Empty gone sessions (no `tasks/` or `agents/` files) expire after
///   `empty_retention_ms` AND are capped at `max_empty` (oldest-first).
/// - Artifact-bearing gone sessions expire after `retention_ms` AND are capped
///   at `max_retained` (oldest-first).
///
/// Sessions in `keep` (connected, or owning running/lingering work) are never
/// candidates, nor are those whose pi is alive ([`owner_alive`]). Neither is
/// one that [`owes_wake`], however old, nor one that cannot be looked at.
/// None of these counts toward a cap. A session whose records were written too
/// recently to tell a later write apart is no candidate in this sweep, and
/// its records are not read. `cache` carries what was read from one
/// sweep to the next.
pub fn scan_tiered(
    home: &Path,
    keep: &HashSet<String>,
    retention_ms: u64,
    empty_retention_ms: u64,
    cache: &mut ScanCache,
) -> Vec<Candidate> {
    scan_tiered_at(
        home,
        keep,
        retention_ms,
        empty_retention_ms,
        MAX_RETAINED_SESSIONS,
        MAX_EMPTY_SESSIONS,
        now_ms(),
        cache,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn scan_tiered_at(
    home: &Path,
    keep: &HashSet<String>,
    retention_ms: u64,
    empty_retention_ms: u64,
    max_retained: usize,
    max_empty: usize,
    now: u64,
    cache: &mut ScanCache,
) -> Vec<Candidate> {
    let mut found = Vec::new();
    let Ok(dirs) = fs::read_dir(home.join("sessions")) else {
        return found;
    };
    let mut kept_empty: Vec<(u64, Candidate)> = Vec::new();
    let mut kept_artifacts: Vec<(u64, Candidate)> = Vec::new();
    let mut unseen = Unseen::default();
    let mut present = HashSet::new();
    for d in dirs.flatten() {
        if !d.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let sid = d.file_name().to_string_lossy().into_owned();
        present.insert(sid.clone());
        if keep.contains(&sid) {
            continue;
        }
        let path = d.path();
        // Not left to the commit: by then its teardown may have removed the
        // marker and written what this scan did not read.
        match read_owner(&path) {
            Ok(false) => {}
            Ok(true) => continue,
            Err(e) => {
                unseen.keep(&sid, e);
                continue;
            }
        }
        // Stamped before anything in it is read.
        let stamp = settled_agents_stamp(&path, now);
        let looked = session_dir_has_artifacts(&path)
            .and_then(|artifacts| Ok((artifacts, last_activity_ms(&path)?)));
        let (has_artifacts, last) = match looked {
            Ok(looked) => looked,
            Err(e) => {
                unseen.keep(&sid, e);
                continue;
            }
        };
        let Some(agents) = stamp else {
            continue;
        };
        let candidate = Candidate { sid, path, agents };
        let ttl = if has_artifacts {
            retention_ms
        } else {
            empty_retention_ms
        };
        if now.saturating_sub(last) >= ttl {
            let owes = has_artifacts && removal_barred_now(cache, &candidate, &mut unseen);
            if !owes {
                found.push(candidate);
            }
            continue;
        }
        if has_artifacts {
            kept_artifacts.push((last, candidate));
        } else {
            kept_empty.push((last, candidate));
        }
    }
    // Enforce cardinality caps oldest-first so burst workloads cannot blow disk/RAM.
    if kept_empty.len() > max_empty {
        kept_empty.sort_by_key(|(ts, _)| *ts);
        let excess = kept_empty.len() - max_empty;
        found.extend(kept_empty.into_iter().take(excess).map(|(_, c)| c));
    }
    // Read only when the cap bites: it takes every record of every session.
    if kept_artifacts.len() > max_retained {
        kept_artifacts.retain(|(_, c)| !removal_barred(cache, c, &mut unseen));
    }
    if kept_artifacts.len() > max_retained {
        kept_artifacts.sort_by_key(|(ts, _)| *ts);
        let excess = kept_artifacts.len() - max_retained;
        // One that is barred after all leaves the cap exceeded until the
        // next sweep, which counts without it.
        found.extend(
            kept_artifacts
                .into_iter()
                .take(excess)
                .map(|(_, c)| c)
                .filter(|c| !removal_barred_now(cache, c, &mut unseen)),
        );
    }
    cache.wakes.retain(|sid, _| present.contains(sid));
    unseen.log(home);
    found.sort_by(|a, b| a.sid.cmp(&b.sid));
    found
}

/// Whether the session's records keep it: a wake is owed, or they cannot be
/// read to tell.
fn removal_barred(cache: &mut ScanCache, session: &Candidate, unseen: &mut Unseen) -> bool {
    cache.owes_wake(session).unwrap_or_else(|e| {
        unseen.keep(&session.sid, e);
        true
    })
}

/// [`removal_barred`] for a session about to be chosen for removal, off the
/// daemon's locks: a remembered "no" is read again. The cost is the records of
/// the sessions a sweep chooses; the ones it keeps are not read again.
fn removal_barred_now(cache: &mut ScanCache, session: &Candidate, unseen: &mut Unseen) -> bool {
    if cache
        .wakes
        .get(&session.sid)
        .is_some_and(|&(_, owes)| !owes)
    {
        cache.wakes.remove(&session.sid);
    }
    removal_barred(cache, session, unseen)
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
    /// The parent a load gives a claimed record back to.
    claimed_from: Option<String>,
    #[serde(default)]
    claimed: bool,
    driver: Option<String>,
}

/// A control record the disk sweep chose. Nothing is deleted until
/// `Hosted::commit_record_removals` takes it under the hosted lock.
pub struct RecordRemoval {
    pub id: String,
    /// The record and its prompt as they were when read.
    record: Option<FileStamp>,
    prompt: Option<FileStamp>,
}

type FileStamp = (u64, SystemTime);

/// `None`: no file, or none that can be looked at.
fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

/// Choose among `<home>/agents/*.json`, scan only: those not in `keep_ids` older than
/// `retention_ms`, then whatever [`over_parked_caps`] selects among all records
/// on disk, loaded or not. A record's age is its persisted `idle_since`, else
/// its mtime. Records in `keep_ids` stay. `now` is when `keep_ids` was taken:
/// neither rule removes a record written since. A record that cannot be read
/// stays. Without `claims_saved` a
/// record carrying a user's claim is the only copy of it, and stays.
pub fn scan_agent_records_at(
    home: &Path,
    keep_ids: &HashSet<String>,
    retention_ms: u64,
    max_per_parent: usize,
    max_parked: usize,
    now: u64,
    claims_saved: bool,
) -> Vec<RecordRemoval> {
    let mut chosen = Vec::new();
    let Ok(rd) = fs::read_dir(home.join("agents")) else {
        return chosen;
    };
    let mut records = Vec::new();
    let mut seen: HashMap<String, RecordRemoval> = HashMap::new();
    let (mut unread, mut first_unread) = (0, None);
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
        // Before the read: a change after this is seen at the commit.
        let removal = RecordRemoval::of(home, stem);
        let bytes = match if_present(fs::read(&path)) {
            Ok(bytes) => bytes,
            // It may carry a claim: stays, and counts toward no cap.
            Err(e) => {
                unread += 1;
                first_unread.get_or_insert_with(|| (stem.to_string(), e));
                continue;
            }
        };
        let stamp: RecordStamp = bytes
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
            chosen.push(removal);
            continue;
        }
        seen.insert(stem.to_string(), removal);
        records.push(ParkedStamp {
            idle_since,
            child_id: stem.to_string(),
            parent: stamp.claimed_from.or(stamp.parent_session),
            held,
        });
    }
    if let Some((id, error)) = first_unread {
        crate::lifecycle::log_line(
            home,
            &format!("gc: kept {unread} agent record(s) it could not read, first {id}: {error}"),
        );
    }
    let over = over_parked_caps(records, max_per_parent, max_parked);
    chosen.extend(over.iter().filter_map(|id| seen.remove(id)));
    chosen
}

impl RecordRemoval {
    fn of(home: &Path, id: &str) -> RecordRemoval {
        let (record, prompt) = record_paths(home, id);
        RecordRemoval {
            id: id.to_string(),
            record: file_stamp(&record),
            prompt: file_stamp(&prompt),
        }
    }
}

/// Whether the prompt at `path` is past `ORPHAN_PROMPT_GRACE_MS`. A younger
/// one may be what a spawn under way is about to read, so nothing removes it,
/// with its record or without.
pub(crate) fn prompt_is_old(path: &Path, now: u64) -> bool {
    fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .is_some_and(|d| now.saturating_sub(d.as_millis() as u64) >= ORPHAN_PROMPT_GRACE_MS)
}

/// Move a chosen record and its old prompt into the trash, which the caller
/// has made, for [`empty_trash`], unless either changed since the scan.
pub(crate) fn trash_record(home: &Path, chosen: &RecordRemoval) -> bool {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let trash = trash_dir(home);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let target = |ext: &str| trash.join(format!("{}-r{seq}.{ext}", now_ms()));
    let (record, prompt) = record_paths(home, &chosen.id);
    if file_stamp(&record) != chosen.record || file_stamp(&prompt) != chosen.prompt {
        return false;
    }
    if fs::rename(record, target("json")).is_err() {
        return false;
    }
    if prompt_is_old(&prompt, now_ms()) {
        let _ = fs::rename(prompt, target("md"));
    }
    true
}

fn record_paths(home: &Path, id: &str) -> (PathBuf, PathBuf) {
    let agents = home.join("agents");
    (
        agents.join(format!("{id}.json")),
        agents.join("prompts").join(format!("{id}.md")),
    )
}

/// Remove prompt files whose `<child_id>.json` does not exist and that are
/// past `ORPHAN_PROMPT_GRACE_MS`.
// deferred: leaving alone an `agents/prompts/` that is itself a link to a directory | impact: a user who links it to a directory with other `.md` files loses the old ones | trigger: a report of files gone from a linked prompts directory
pub fn sweep_orphan_prompts(home: &Path, keep_ids: &HashSet<String>, now: u64) {
    let prompts_dir = home.join("agents").join("prompts");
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
            if prompt_is_old(&path, now)
                && !keep_ids.contains(stem)
                && !agents_dir.join(format!("{stem}.json")).exists()
            {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

// deferred: a count or byte cap on the subagent session archive, which has only a time limit (60d by default; owner 2026-12-28: watch it on the /famulus Storage page first) | impact: heavy subagent use can fill the disk within the retention | trigger: the Storage page shows the archive growing past what is acceptable
/// A cold subagent session file past `retention_ms` and not just written (a
/// child launched a moment ago may still be writing it).
pub fn archive_expired(path: &Path, retention_ms: u64, now: u64) -> bool {
    let mtime = fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    mtime > 0
        && now.saturating_sub(mtime) >= retention_ms
        && mtime.saturating_add(MTIME_SLACK_MS) <= now
}

/// The expired subagent session archives under `<home>/agents/sessions/`
/// (default 60d / 2 months), scan only: what is in use is decided when the
/// removal is committed (`Hosted::commit_archive_removals`).
pub fn scan_subagent_sessions(home: &Path, retention_ms: u64) -> Vec<PathBuf> {
    scan_subagent_sessions_at(home, retention_ms, now_ms())
}

pub fn scan_subagent_sessions_at(home: &Path, retention_ms: u64, now: u64) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(home.join("agents").join("sessions")) else {
        return Vec::new();
    };
    // The archive's own regular files. pi with `--session-dir` and the
    // migration make no directory there, and a link may lead anywhere.
    let mut found: Vec<PathBuf> = rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path())
        .filter(|path| {
            path.extension().and_then(|e| e.to_str()) == Some("jsonl")
                && archive_expired(path, retention_ms, now)
        })
        .collect();
    found.sort();
    found
}

/// Put a directory's mtime well behind the clock, as of a session at rest.
#[cfg(test)]
pub(crate) fn age_dir(dir: &Path) {
    set_dir_mtime(dir, SystemTime::now() - Duration::from_secs(10));
}

#[cfg(test)]
fn set_dir_mtime(dir: &Path, at: SystemTime) {
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_BACKUP_SEMANTICS: without it a directory does not open.
        options.write(true).custom_flags(0x0200_0000);
    }
    options.open(dir).unwrap().set_modified(at).unwrap();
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

    /// Scan and commit with nothing in between.
    fn sweep_agents_disk_at(
        h: &Path,
        keep: &HashSet<String>,
        retention_ms: u64,
        max_per_parent: usize,
        max_parked: usize,
        now: u64,
        claims_saved: bool,
    ) -> Vec<String> {
        let chosen = scan_agent_records_at(
            h,
            keep,
            retention_ms,
            max_per_parent,
            max_parked,
            now,
            claims_saved,
        );
        fs::create_dir_all(trash_dir(h)).unwrap();
        let mut removed: Vec<String> = chosen
            .into_iter()
            .filter(|c| trash_record(h, c))
            .map(|c| c.id)
            .collect();
        sweep_orphan_prompts(h, keep, now);
        removed.sort();
        removed
    }

    fn session(h: &Path, sid: &str) {
        let d = h.join("sessions").join(sid);
        fs::create_dir_all(d.join("tasks")).unwrap();
        fs::write(d.join("tasks").join("sh_1.json"), "{}").unwrap();
        fs::write(d.join("events.jsonl"), "").unwrap();
    }

    /// What the daemon's commit does with what a scan found.
    fn remove(found: Vec<Candidate>) -> Vec<String> {
        found
            .into_iter()
            .filter(|c| c.records_unchanged() && fs::remove_dir_all(&c.path).is_ok())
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
            &mut ScanCache::default(),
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

    /// A gone session with one finished agent record, at rest.
    fn agent_session(h: &Path, sid: &str, wake_due: bool) {
        let agents = h.join("sessions").join(sid).join("agents");
        fs::create_dir_all(&agents).unwrap();
        write_record(h, sid, wake_due);
        age_dir(&agents);
    }

    /// Replaced by rename, as the extension writes it.
    fn write_record(h: &Path, sid: &str, wake_due: bool) {
        let agents = h.join("sessions").join(sid).join("agents");
        let record = serde_json::json!({"status": "completed", "wake_due": wake_due});
        fs::write(agents.join("record.tmp"), record.to_string()).unwrap();
        fs::rename(agents.join("record.tmp"), agents.join("ch_a.json")).unwrap();
    }

    fn record_reads() -> u64 {
        RECORD_READS.with(std::cell::Cell::get)
    }

    #[test]
    fn a_sweep_over_unchanged_sessions_reads_no_record_again() {
        let h = home("unchanged");
        for sid in ["a", "b", "c"] {
            agent_session(&h, sid, false);
        }
        agent_session(&h, "owes", true);
        let day = 86_400_000;
        // Over the cap of one, and nothing expired; then everything expired.
        for retention in [day, 0] {
            let mut cache = ScanCache::default();
            let mut scan = || {
                let keep = HashSet::new();
                let found =
                    scan_tiered_at(&h, &keep, retention, retention, 1, 1, now_ms(), &mut cache);
                found.into_iter().map(|c| c.sid).collect::<Vec<_>>()
            };
            let first = scan();
            let before = record_reads();
            assert_eq!(scan(), first);
            // Only of the sessions chosen for removal, which these scans never
            // carry out: one record each.
            let chosen = first.len() as u64;
            assert_eq!(record_reads(), before + chosen, "retention {retention}");
            assert!(!first.contains(&"owes".to_string()), "{first:?}");
        }
        fs::remove_dir_all(&h).ok();
    }

    #[test]
    fn a_session_whose_records_changed_is_read_again() {
        let h = home("changed");
        agent_session(&h, "s", false);
        let mut cache = ScanCache::default();
        let mut scan = || {
            let keep = HashSet::new();
            scan_tiered_at(&h, &keep, 0, 0, 10, 10, now_ms(), &mut cache).len()
        };
        // Aged again each time: at rest, but not as the cache saw it.
        let rewrite = |wake_due| {
            write_record(&h, "s", wake_due);
            age_dir(&h.join("sessions/s/agents"));
        };
        assert_eq!(scan(), 1);
        rewrite(true);
        assert_eq!(scan(), 0);
        rewrite(false);
        assert_eq!(scan(), 1);
        fs::remove_dir_all(&h).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_session_that_cannot_be_looked_at_is_kept() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: takes no arguments and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let h = home("unreadable");
        let locked = |sid: &str, name: &str| {
            let dir = h.join("sessions").join(sid);
            fs::create_dir_all(dir.join("agents")).unwrap();
            fs::create_dir_all(dir.join("tasks")).unwrap();
            let path = dir.join(name);
            if name == "owner.json" {
                fs::write(&path, r#"{"pid":1}"#).unwrap();
            } else {
                fs::write(path.join("kept.json"), "{}").unwrap();
            }
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
            path
        };
        let paths = [
            locked("agents", "agents"),
            locked("tasks", "tasks"),
            locked("owner", "owner.json"),
        ];
        // As an empty session it would be long expired; as one with
        // artifacts too.
        for retention in [86_400_000, 0] {
            let mut cache = ScanCache::default();
            let (keep, now) = (HashSet::new(), now_ms() + 1);
            let found = scan_tiered_at(&h, &keep, retention, 0, 10, 10, now, &mut cache);
            let sids: Vec<String> = found.into_iter().map(|c| c.sid).collect();
            assert_eq!(sids, [""; 0], "retention {retention}");
        }
        assert!(owner_alive(&h.join("sessions/owner")));
        let log = fs::read_to_string(h.join("manager.log")).unwrap();
        assert_eq!(log.matches("could not look at").count(), 2, "{log}");
        for path in paths {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::remove_dir_all(&h).ok();
    }

    /// Losing read permission does not move the directory's mtime, so the
    /// remembered "no wake owed" still carries the stamp it was read under.
    #[cfg(unix)]
    #[test]
    fn a_remembered_no_wake_does_not_remove_a_record_that_became_unreadable() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: takes no arguments and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        // Chosen by expiry, and by the cap.
        for (retention, max_retained) in [(0, 10), (86_400_000, 0)] {
            let h = home(&format!("stale-no-wake-{max_retained}"));
            agent_session(&h, "s", false);
            let mut cache = ScanCache::default();
            let mut scan = |retention, max_retained| {
                let keep = HashSet::new();
                let found = scan_tiered_at(
                    &h,
                    &keep,
                    retention,
                    retention,
                    max_retained,
                    10,
                    now_ms(),
                    &mut cache,
                );
                found.into_iter().map(|c| c.sid).collect::<Vec<_>>()
            };
            // Over the cap of one beside a newer session, which is retained
            // with its answer remembered.
            assert_eq!(scan(86_400_000, 10), [""; 0]);
            agent_session(&h, "newer", false);
            assert_eq!(scan(86_400_000, 1).len(), 1);
            fs::remove_dir_all(h.join("sessions/newer")).unwrap();
            assert_eq!(scan(0, 10), ["s"], "primed");

            let record = h.join("sessions/s/agents/ch_a.json");
            fs::set_permissions(&record, fs::Permissions::from_mode(0o000)).unwrap();
            assert_eq!(scan(retention, max_retained), [""; 0]);

            fs::set_permissions(&record, fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(scan(retention, max_retained), ["s"]);
            fs::remove_dir_all(&h).ok();
        }
    }

    #[test]
    fn a_session_whose_records_were_just_written_is_no_candidate_and_is_not_read() {
        let h = home("unsettled");
        agent_session(&h, "s", false);
        write_record(&h, "s", false);
        let now = now_ms();
        let before = record_reads();
        // Expired, and over the cap.
        let none = HashSet::new();
        assert_eq!(sweep_tiered_at(&h, &none, 0, 0, 10, 10, now), [""; 0]);
        assert_eq!(
            sweep_tiered_at(&h, &none, 86_400_000, 0, 0, 10, now),
            [""; 0]
        );
        assert_eq!(record_reads(), before);
        assert_eq!(sweep_tiered_at(&h, &none, 0, 0, 10, 10, now + 5_000), ["s"]);
        fs::remove_dir_all(&h).ok();
    }

    /// As after the clock was set back.
    #[test]
    fn a_records_stamp_in_the_future_does_not_keep_a_session_for_good() {
        let h = home("future");
        let now = now_ms();
        let none = HashSet::new();
        let written = |sid: &str, ahead_ms: u64| {
            agent_session(&h, sid, false);
            let at = UNIX_EPOCH + Duration::from_millis(now + ahead_ms);
            set_dir_mtime(&h.join("sessions").join(sid).join("agents"), at);
        };
        written("far", 3_600_000);
        written("near", 1_000);
        // Within the slack of the clock: a second write might not show.
        assert_eq!(sweep_tiered_at(&h, &none, 0, 0, 10, 10, now), ["far"]);
        assert_eq!(
            sweep_tiered_at(&h, &none, 0, 0, 10, 10, now + 4_000),
            ["near"]
        );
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

    /// The extension rewrites a child's prompt just before respawning it, and
    /// the sweep may already have chosen that child's expired record.
    #[test]
    fn a_fresh_prompt_outlives_its_expired_record() {
        let h = home("agents-record-fresh-prompt");
        let prompts = h.join("agents").join("prompts");
        fs::create_dir_all(&prompts).unwrap();
        let aged = |path: &Path, ms: u64| {
            fs::write(path, "{}").unwrap();
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_millis(ms))
                .unwrap();
        };
        aged(&h.join("agents/ch_fresh.json"), 60_000);
        aged(&prompts.join("ch_fresh.md"), 0);
        aged(&h.join("agents/ch_stale.json"), 60_000);
        aged(&prompts.join("ch_stale.md"), ORPHAN_PROMPT_GRACE_MS + 1_000);
        let none = HashSet::new();

        let removed = sweep_agents_disk_at(&h, &none, 0, 10, 10, now_ms(), true);

        assert_eq!(removed, ["ch_fresh", "ch_stale"]);
        assert!(!h.join("agents/ch_fresh.json").exists());
        assert!(prompts.join("ch_fresh.md").exists());
        assert!(!prompts.join("ch_stale.md").exists());
        // Kept only until it is an old orphan.
        sweep_agents_disk_at(&h, &none, 0, 10, 10, now_ms() + 3_600_000, true);
        assert!(!prompts.join("ch_fresh.md").exists());
        fs::remove_dir_all(&h).ok();
    }

    /// Whether it carries a claim cannot be told.
    #[cfg(unix)]
    #[test]
    fn sweep_agents_disk_keeps_a_record_it_cannot_read() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: takes no arguments and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let h = home("agents-unreadable");
        let prompts = h.join("agents").join("prompts");
        fs::create_dir_all(&prompts).unwrap();
        for id in ["ch_a", "ch_b", "ch_open"] {
            fs::write(h.join(format!("agents/{id}.json")), "{}").unwrap();
            fs::write(prompts.join(format!("{id}.md")), "sys").unwrap();
        }
        let mode = |id: &str, mode| {
            let path = h.join(format!("agents/{id}.json"));
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };
        mode("ch_a", 0o000);
        mode("ch_b", 0o000);
        let later = now_ms() + ORPHAN_PROMPT_GRACE_MS + 1_000;
        let none = HashSet::new();

        // Expired; and over caps of none. The unreadable count toward neither.
        for (retention, cap) in [(0, 10), (86_400_000, 0)] {
            let removed = sweep_agents_disk_at(&h, &none, retention, cap, cap, later, true);
            let expected: &[&str] = if retention == 0 { &["ch_open"] } else { &[] };
            assert_eq!(removed, expected);
            for kept in ["ch_a", "ch_b"] {
                assert!(h.join(format!("agents/{kept}.json")).exists(), "{kept}");
                assert!(prompts.join(format!("{kept}.md")).exists(), "{kept}");
            }
        }
        let log = fs::read_to_string(h.join("manager.log")).unwrap();
        assert_eq!(log.matches("could not read").count(), 2, "{log}");
        assert!(log.contains("kept 2 agent record(s)"), "{log}");
        mode("ch_a", 0o600);
        mode("ch_b", 0o600);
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

    /// A claimed record is its original parent's again at the next load, and
    /// is counted as such.
    #[test]
    fn sweep_agents_disk_counts_a_claimed_record_for_its_original_parent() {
        let h = home("agents-claimed-parent");
        fs::create_dir_all(h.join("agents")).unwrap();
        let record = |id: &str, v: serde_json::Value| {
            fs::write(h.join(format!("agents/{id}.json")), v.to_string()).unwrap();
        };
        let now = now_ms() + 5_000;
        record(
            "ch_taken",
            serde_json::json!({"parent_session": "claimer", "claimed_from": "s1", "idle_since": now - 2_000}),
        );
        record(
            "ch_own",
            serde_json::json!({"parent_session": "s1", "idle_since": now - 1_000}),
        );
        let removed = sweep_agents_disk_at(&h, &HashSet::new(), 86_400_000, 1, 10, now, true);
        assert_eq!(removed, ["ch_taken"]);
        assert!(h.join("agents/ch_own.json").exists());
        fs::remove_dir_all(&h).ok();
    }

    #[test]
    fn the_subagent_session_scan_defaults_to_60d() {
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
        let old = sdir.join("2026-10-01_ch_old.jsonl");
        fs::write(&old, "{}\n").unwrap();
        let now = now_ms();
        let day = 86_400_000;
        let keep = DEFAULT_SUBAGENT_SESSION_RETENTION_MS;
        assert!(scan_subagent_sessions_at(&h, keep, now + 59 * day).is_empty());
        assert_eq!(scan_subagent_sessions_at(&h, keep, now + 61 * day), [old]);
        fs::remove_dir_all(&h).ok();
    }
}
