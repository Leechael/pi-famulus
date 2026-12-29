//! Retention (§3.2): for sessions that are gone, and for finished tasks.
//!
//! A pi session's work leaves the listings (`ls`, `sessions`) as soon as the
//! session disconnects. Its files (task records and output, agent records and
//! transcripts, events.jsonl) stay on disk for `goneSessionRetention` (default
//! 24h) so `show`, `agent` and `events` still work for a post-mortem or after
//! `pi --resume`; then the daemon deletes `sessions/<sid>/` and forgets the
//! session's tasks. A directory with no task and no agent record goes after
//! `emptySessionRetention` (default 5m), and over a count the oldest go first.
//! Kept: a session that is connected or still has work, one whose pi is alive,
//! one that owes a completion wake, and one that cannot be read.
//!
//! Within any session, connected or not, a finished task's files (record,
//! output, stderr) are deleted `finishedTaskRetention` (default 24h) after
//! it ended, so a pi session left open for days does not keep every
//! command's output. A task whose process group still lingers is kept.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Default retention for a gone session's files.
pub const DEFAULT_RETENTION_MS: u64 = 24 * 3_600_000;
/// Default retention for a gone session with no task and no agent record.
pub const DEFAULT_EMPTY_RETENTION_MS: u64 = 5 * 60_000;
/// Default retention for the control record of a parked hosted child.
pub const DEFAULT_PARKED_AGENT_RETENTION_MS: u64 = 24 * 3_600_000;
/// Default retention for a child's conversation in the archive.
pub const DEFAULT_SUBAGENT_SESSION_RETENTION_MS: u64 = 60 * 24 * 3_600_000;
/// Default retention for a finished task's files.
pub const DEFAULT_TASK_RETENTION_MS: u64 = 24 * 3_600_000;
/// Finished tasks kept per session and in all; over either the oldest go.
pub const MAX_FINISHED_TASKS_PER_SESSION: usize = 500;
pub const MAX_FINISHED_TASKS: usize = 2_000;
/// Control records of parked children kept per parent session and in all.
pub const MAX_PARKED_AGENTS_PER_SESSION: usize = 64;
pub const MAX_PARKED_AGENTS: usize = 256;
const MIN_SUBAGENT_SESSION_RETENTION_MS: u64 = 24 * 3_600_000;
/// A prompt younger than this is never removed: the extension writes it
/// before `agent_spawn`, and the record appears only after pi has answered.
const PROMPT_GRACE_MS: u64 = 10 * 60_000;
/// Gone session directories kept, empty and with content.
pub const MAX_EMPTY_SESSIONS: usize = 256;
pub const MAX_RETAINED_SESSIONS: usize = 2_000;
/// `agents/` written this recently may be written again without its mtime
/// moving, as file times are coarse.
const MTIME_SLACK_MS: u64 = 2_000;
/// Sweep cadence bounds: every minute, more often for a shorter retention, at
/// most once a second.
const MIN_INTERVAL_MS: u64 = 1_000;
const MAX_INTERVAL_MS: u64 = 60_000;
/// The first tick comes within this long of a start.
pub const FIRST_SWEEP_MAX_MS: u64 = 10_000;

/// `goneSessionRetention` from `<home>/config.json` ("24h", "30m", "0s"…).
/// Absent or unreadable config means the default; an invalid value is an
/// error so the caller can log it (and `doctor` can flag it).
pub fn retention_ms(home: &Path) -> Result<u64, String> {
    config_duration(home, "goneSessionRetention", DEFAULT_RETENTION_MS)
}

/// `emptySessionRetention` from `<home>/config.json`, like [`retention_ms`].
pub fn empty_retention_ms(home: &Path) -> Result<u64, String> {
    config_duration(home, "emptySessionRetention", DEFAULT_EMPTY_RETENTION_MS)
}

/// `parkedAgentRetention` from `<home>/config.json`, like [`retention_ms`].
pub fn parked_agent_retention_ms(home: &Path) -> Result<u64, String> {
    config_duration(
        home,
        "parkedAgentRetention",
        DEFAULT_PARKED_AGENT_RETENTION_MS,
    )
}

/// `subagentSessionRetention` from `<home>/config.json`, like [`retention_ms`].
/// Below a day it is invalid: a bare number is seconds and `m` minutes, so a
/// value meant as days or months would delete the archive within minutes.
pub fn subagent_session_retention_ms(home: &Path) -> Result<u64, String> {
    let ms = config_duration(
        home,
        "subagentSessionRetention",
        DEFAULT_SUBAGENT_SESSION_RETENTION_MS,
    )?;
    if ms < MIN_SUBAGENT_SESSION_RETENTION_MS {
        return Err("subagentSessionRetention is below the minimum of 1d".into());
    }
    Ok(ms)
}

/// `finishedTaskRetention` from `<home>/config.json`, like [`retention_ms`].
pub fn task_retention_ms(home: &Path) -> Result<u64, String> {
    config_duration(home, "finishedTaskRetention", DEFAULT_TASK_RETENTION_MS)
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

/// Call between two batches of a sweep, with no lock held. A mutex is not
/// fair: a loop that takes it again at once keeps a waiting request out until
/// its last batch. A sleep and not a yield, as the woken waiter has to be
/// running before the lock is taken again. For blocking threads only.
pub(crate) fn pause_between_batches() {
    std::thread::sleep(std::time::Duration::from_millis(1));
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

/// Whether the session has a task or an agent record.
fn has_content(dir: &Path) -> io::Result<bool> {
    for sub in ["tasks", "agents"] {
        if let Some(mut entries) = if_present(fs::read_dir(dir.join(sub)))? {
            if entries.next().transpose()?.is_some() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

// Not `sys::pid_alive`: on Windows that one answers "no" when it cannot look,
// and a guard before a deletion must not act on a doubt.
/// Whether `pid` may still be running: anything but "no such process" is
/// taken to mean it is.
#[cfg(unix)]
fn pid_may_be_alive(pid: u32) -> bool {
    // SAFETY: signal 0 is a pure existence check; it delivers nothing.
    let rc = unsafe { libc::kill(pid as i32, 0) };
    rc == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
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

/// Whether the pi named in `<session dir>/owner.json` may still be running.
/// Such a session may be written to without being connected. No marker means
/// no owner; one that does not say which process it is, or a process that
/// cannot be asked about, counts as alive. `Err`: the marker cannot be read.
fn read_owner(session_dir: &Path) -> io::Result<bool> {
    #[derive(serde::Deserialize)]
    struct Owner {
        pid: u32,
    }
    let Some(bytes) = if_present(fs::read(session_dir.join("owner.json")))? else {
        return Ok(false);
    };
    Ok(match serde_json::from_slice::<Owner>(&bytes) {
        // 0 and what does not fit a pid_t would probe something else.
        Ok(Owner { pid }) if pid > 0 && i32::try_from(pid).is_ok() => pid_may_be_alive(pid),
        _ => true,
    })
}

/// [`read_owner`], a marker that cannot be read counting as alive.
pub fn owner_alive(session_dir: &Path) -> bool {
    read_owner(session_dir).unwrap_or(true)
}

/// The mtime of `<session dir>/agents`, `None` without one. The extension
/// replaces a record by rename (the daemon writes none), and each rename or
/// unlink moves it.
fn agents_mtime(session_dir: &Path) -> io::Result<Option<SystemTime>> {
    if_present(fs::metadata(session_dir.join("agents")))?
        .map(|meta| meta.modified())
        .transpose()
}

/// A gone session directory the scan found removable. Nothing is deleted
/// until the daemon commits it under its state lock.
pub struct Candidate {
    pub sid: String,
    pub path: PathBuf,
    /// [`agents_mtime`] from before the scan read anything of the records.
    agents: Option<SystemTime>,
}

impl Candidate {
    /// Whether the scan's answer about owed wakes still holds for the
    /// directory, wherever it now is: a rename of it moves no mtime under it.
    /// Looks, and reads nothing: the daemon asks under its state lock.
    pub(crate) fn records_unchanged_at(&self, session_dir: &Path) -> bool {
        agents_mtime(session_dir).is_ok_and(|now| now == self.agents)
    }
}

/// Whether a finished agent of the session still owes its parent the
/// completion wake. What does not parse does not; what cannot be read is an
/// error, unless another record owes one.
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

/// The sessions a sweep kept because it could not read them.
#[derive(Default)]
struct Unread {
    count: usize,
    first: Option<(String, io::Error)>,
}

impl Unread {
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
                &format!("gc: kept {count} session(s) it could not read, first {sid}: {error}"),
            );
        }
    }
}

/// Whether the session's records keep it: a wake is owed, or they cannot be
/// read to tell.
fn barred(session: &Candidate, unread: &mut Unread) -> bool {
    owes_wake(&session.path).unwrap_or_else(|e| {
        unread.keep(&session.sid, e);
        true
    })
}

/// What a sweep knows of one gone session without reading its records; `None`
/// for one it leaves alone.
fn look(path: &Path) -> io::Result<Option<(Option<SystemTime>, bool, u64)>> {
    // The owner first: a pi records a wake before it removes its marker, so
    // one found gone here has written what the stamp below covers.
    if read_owner(path)? {
        return Ok(None);
    }
    // Before anything of the records is read.
    let agents = agents_mtime(path)?;
    if let Some(at) = agents {
        let at = at
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_millis() as u64;
        if now_ms().abs_diff(at) < MTIME_SLACK_MS {
            return Ok(None);
        }
    }
    Ok(Some((agents, has_content(path)?, last_activity_ms(path)?)))
}

/// The session directories to remove, outside `keep`, the sessions that are
/// connected or have work. Scan only, and without the daemon's lock: every
/// answer is asked again, or its stamp compared, when the removal is committed.
///
/// A directory is chosen when its newest file is older than its retention,
/// empty or with content, then the oldest of those left beyond the cap of its
/// kind. One that owes a wake is never chosen and counts toward no cap.
/// Records are read for the expired ones, and for all with content only while
/// there are more of those than the cap.
pub fn scan_sessions(
    home: &Path,
    keep: &HashSet<String>,
    retention_ms: u64,
    empty_retention_ms: u64,
) -> Vec<Candidate> {
    let mut chosen = Vec::new();
    let Ok(dirs) = fs::read_dir(home.join("sessions")) else {
        return chosen;
    };
    let mut empty: Vec<(u64, Candidate)> = Vec::new();
    let mut content: Vec<(u64, Candidate)> = Vec::new();
    let mut unread = Unread::default();
    for d in dirs.flatten() {
        if !d.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let sid = d.file_name().to_string_lossy().into_owned();
        if keep.contains(&sid) {
            continue;
        }
        let path = d.path();
        let (agents, has_content, last) = match look(&path) {
            Ok(Some(seen)) => seen,
            Ok(None) => continue,
            Err(e) => {
                unread.keep(&sid, e);
                continue;
            }
        };
        let session = Candidate { sid, path, agents };
        let ttl = if has_content {
            retention_ms
        } else {
            empty_retention_ms
        };
        if now_ms().saturating_sub(last) >= ttl {
            if !(has_content && barred(&session, &mut unread)) {
                chosen.push(session);
            }
        } else if has_content {
            content.push((last, session));
        } else {
            empty.push((last, session));
        }
    }
    if content.len() > MAX_RETAINED_SESSIONS {
        content.retain(|(_, c)| !barred(c, &mut unread));
    }
    for (mut kept, cap) in [
        (empty, MAX_EMPTY_SESSIONS),
        (content, MAX_RETAINED_SESSIONS),
    ] {
        kept.sort_by_key(|(last, _)| *last);
        let excess = kept.len().saturating_sub(cap);
        chosen.extend(kept.into_iter().take(excess).map(|(_, c)| c));
    }
    unread.log(home);
    chosen
}

/// Whether the prompt at `path` is old enough to be removed.
pub(crate) fn prompt_is_old(path: &Path) -> bool {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .is_some_and(|at| now_ms().saturating_sub(at.as_millis() as u64) >= PROMPT_GRACE_MS)
}

/// Whether `file` is a regular file last written `retention_ms` ago, and not
/// just now whatever the retention.
pub(crate) fn archive_expired(file: &Path, retention_ms: u64) -> bool {
    let Ok(meta) = fs::symlink_metadata(file) else {
        return false;
    };
    let written = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok());
    meta.is_file()
        && written.is_some_and(|at| {
            now_ms().saturating_sub(at.as_millis() as u64) >= retention_ms.max(MTIME_SLACK_MS)
        })
}

/// The expired conversations in the archive, scan only: the `.jsonl` files
/// directly in it, no link followed. None when the archive is a link.
pub fn scan_archive(home: &Path, retention_ms: u64) -> Vec<PathBuf> {
    let archive = home.join("agents").join("sessions");
    if is_link(&archive) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(archive) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
        .filter(|p| archive_expired(p, retention_ms))
        .collect();
    found.sort();
    found
}

/// Where committed session directories are renamed to. Outside `sessions/`,
/// which `inspect`, `top` and the sweep walk.
pub fn trash_dir(home: &Path) -> PathBuf {
    home.join("trash")
}

/// The name, in the trash, of a session directory that is not to be deleted:
/// one under its removal's last look, or one found written to that could not
/// be put back.
// deferred: returning or deleting a `held-` directory in the trash | impact: one that could not be put back, or whose daemon died between the rename and the last look, stays on disk, and what it held is not seen by its pi until moved back by hand | trigger: a report of such a directory, or of the log line naming one
pub(crate) const HELD_PREFIX: &str = "held-";

/// The directories of the home that may be links of the user's making. What
/// they lead to may not be the daemon's, so nothing is removed from one or
/// moved into it while it is a link.
const UNLINKED_DIRS: [&str; 3] = ["trash", "agents/prompts", "agents/sessions"];

/// Whether `dir` is a link, or cannot be looked at to tell.
pub(crate) fn is_link(dir: &Path) -> bool {
    match fs::symlink_metadata(dir) {
        Ok(meta) => meta.file_type().is_symlink(),
        Err(e) => e.kind() != io::ErrorKind::NotFound,
    }
}

/// The one line a sweep logs for each directory it leaves alone as a link.
pub(crate) fn log_linked(home: &Path) {
    for name in UNLINKED_DIRS {
        let dir = home.join(name);
        if is_link(&dir) {
            crate::lifecycle::log_line(
                home,
                &format!(
                    "gc: {} is a link or cannot be looked at; nothing is removed from it or moved into it",
                    dir.display()
                ),
            );
        }
    }
}

/// Delete everything in the trash, including what an earlier daemon left, but
/// for [`HELD_PREFIX`] entries. Each is deleted under a pass of its own; stops
/// when `pass` gives none.
pub fn empty_trash<P>(home: &Path, pass: impl Fn() -> Option<P>) {
    let Ok(entries) = fs::read_dir(trash_dir(home)) else {
        return;
    };
    for e in entries.flatten() {
        if e.file_name().to_string_lossy().starts_with(HELD_PREFIX) {
            continue;
        }
        let Some(_pass) = pass().filter(|_| !is_link(&trash_dir(home))) else {
            return;
        };
        let _ = if e.file_type().is_ok_and(|t| t.is_dir()) {
            fs::remove_dir_all(e.path())
        } else {
            fs::remove_file(e.path())
        };
    }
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
        fs::create_dir_all(&h).unwrap();
        h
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
        assert_eq!(interval_ms(DEFAULT_RETENTION_MS), 60_000);
        fs::remove_dir_all(&h).ok();
    }
}
