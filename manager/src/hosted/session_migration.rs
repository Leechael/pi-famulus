//! Hosted-child Pi session files. Children started before `--session-dir` have
//! theirs in pi's default per-cwd directories; they belong in
//! `<home>/agents/sessions/`.
//!
//! A move is a `rename` (a copy, across devices), never over an existing file,
//! and never of a file that may be in use: the record is persisted after it,
//! and `load()` repairs one a crash left behind. Whatever fails to move stays
//! on the list.

use super::claims::canonical;
use super::start::Plan;
use super::Hosted;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// How many files a pass examines for each it may move.
const EXAMINED_PER_MOVE: usize = 4;

/// A file written more recently than this may still have a pi appending to it.
const QUIET_MS: u64 = 3_600_000;

/// The child id of a `<timestamp>_<child id>.jsonl` session file. Child ids are
/// `ch_` and 8 lowercase hex digits (the extension's `newId`).
pub(super) fn child_id_of(path: &Path) -> Option<&str> {
    let stem = path.file_name()?.to_str()?.strip_suffix(".jsonl")?;
    let at = stem.len().checked_sub(11).filter(|at| *at > 0)?;
    let id = stem.get(at..)?;
    let hex = id.strip_prefix("ch_")?;
    let hex_ok = hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    (hex_ok && stem.get(..at)?.ends_with('_')).then_some(id)
}

/// The directories worth scanning, kept until the migration is done: the
/// records naming them are evicted long before.
fn state_path(home: &Path) -> PathBuf {
    home.join("session-migration.json")
}

/// Atomically: a torn file would forget where to look.
fn write_state(home: &Path, dirs: &[PathBuf]) {
    let path = state_path(home);
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let written = serde_json::to_vec(dirs)
        .map_err(std::io::Error::from)
        .and_then(|bytes| fs::write(&tmp, bytes))
        .and_then(|()| fs::rename(&tmp, &path));
    if let Err(e) = written {
        crate::lifecycle::log_line(home, &format!("session migration: state not saved: {e}"));
    }
}

/// Where `session_file` is now, if it left for the archive without the record
/// hearing of it.
pub(super) fn repointed(archive: &Path, session_file: &str) -> Option<String> {
    let path = Path::new(session_file);
    let moved = archive.join(path.file_name()?);
    (!path.exists() && moved.exists()).then(|| moved.to_string_lossy().into_owned())
}

/// The flat directory the extension passes as `--session-dir`.
pub fn archive_dir(home: &Path) -> PathBuf {
    home.join("agents").join("sessions")
}

/// A directory with the name pi gives a cwd's sessions.
fn is_per_cwd(dir: &Path) -> bool {
    dir.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.len() >= 4 && n.starts_with("--") && n.ends_with("--"))
}

/// Whether `file` is a hosted child's session file: anything in the archive,
/// or a file with a child's name wherever it is. No record or known directory
/// is needed: a pi may open it before the daemon has heard of either.
pub(super) fn is_child_session(home: &Path, file: &Path) -> bool {
    child_id_of(file).is_some()
        || file
            .parent()
            .is_some_and(|dir| same_dir(dir, &archive_dir(home)))
}

/// The session file a control record names, however little else of it parses.
pub(super) fn recorded_file(record: &[u8]) -> Option<PathBuf> {
    #[derive(serde::Deserialize)]
    struct Record {
        session_file: Option<PathBuf>,
    }
    serde_json::from_slice::<Record>(record).ok()?.session_file
}

/// One of pi's session flags in argv: where it sits and what it names.
struct Flag {
    at: usize,
    len: usize,
    name: &'static str,
    value: String,
}

/// Where pi's own arguments start: its first `--mode`, which the extension
/// puts directly after the pi command. What comes before may be a wrapper with
/// its own `--`. Without one, the whole argv is pi's.
fn pi_part(argv: &[String]) -> usize {
    argv.iter()
        .position(|a| a == "--mode" || a.starts_with("--mode="))
        .unwrap_or(0)
}

/// Where pi's arguments end: a `--` terminator of its own, or the argv's end.
fn flags_end(argv: &[String]) -> usize {
    let start = pi_part(argv);
    argv[start..]
        .iter()
        .position(|a| a == "--")
        .map_or(argv.len(), |at| start + at)
}

/// pi's `--session`, `--session-id` and `--session-dir`, as `--flag value` or
/// `--flag=value`.
fn session_flags(argv: &[String]) -> Vec<Flag> {
    let mut found = Vec::new();
    let end = flags_end(argv);
    let mut at = pi_part(argv);
    while at < end {
        let mut len = 1;
        for name in ["--session", "--session-id", "--session-dir"] {
            let value = if argv[at] == name {
                len = 2;
                argv[..end].get(at + 1).cloned()
            } else {
                argv[at]
                    .strip_prefix(name)
                    .and_then(|rest| rest.strip_prefix('='))
                    .map(str::to_string)
            };
            if let Some(value) = value {
                found.push(Flag {
                    at,
                    len,
                    name,
                    value,
                });
                break;
            }
        }
        at += len;
    }
    found
}

/// The session file `argv` tells pi to open.
pub(super) fn session_file_of(argv: &[String]) -> Option<String> {
    session_flags(argv)
        .into_iter()
        .find(|f| f.name == "--session")
        .map(|f| f.value)
}

/// The argv to start a child with, as `plan` decided. A file to open is pi's
/// only session flag. A launch stays as sent, unless a name for a lost file
/// was dropped: then a command without `--session-id`, or with a `--session`,
/// gets a first launch's flags.
pub(super) fn session_argv(
    mut argv: Vec<String>,
    plan: &Plan,
    archive: &Path,
    child_id: &str,
) -> Vec<String> {
    let flags = session_flags(&argv);
    match plan {
        Plan::Open { file, .. } => {
            replace_session_flags(&mut argv, &flags, ["--session".to_string(), file.clone()]);
        }
        Plan::Launch { lost: true }
            if flags.iter().any(|f| f.name == "--session")
                || !flags.iter().any(|f| f.name == "--session-id") =>
        {
            let dir = archive.to_string_lossy().into_owned();
            let launch = ["--session-dir", &dir, "--session-id", child_id].map(String::from);
            replace_session_flags(&mut argv, &flags, launch);
        }
        Plan::Launch { .. } => {}
    }
    argv
}

/// Put `new` where pi's session flags `flags` are: directly after `--mode
/// <value>`; without one, where the first of them was.
fn replace_session_flags(
    argv: &mut Vec<String>,
    flags: &[Flag],
    new: impl IntoIterator<Item = String>,
) {
    let start = pi_part(argv);
    let after_mode = match argv.get(start).map(String::as_str) {
        Some("--mode") => Some(start + 2),
        Some(mode) if mode.starts_with("--mode=") => Some(start + 1),
        _ => None,
    };
    let at = after_mode
        .or_else(|| flags.first().map(|f| f.at))
        .unwrap_or_else(|| flags_end(argv));
    for flag in flags.iter().rev() {
        argv.drain(flag.at..(flag.at + flag.len).min(argv.len()));
    }
    let at = at.min(argv.len());
    argv.splice(at..at, new);
}

/// What one pass did, by child id.
#[derive(Debug, Default)]
pub struct Pass {
    pub moved: Vec<String>,
    pub skipped: Vec<String>,
}

/// The filesystem calls tests stand in for.
#[derive(Clone, Copy)]
struct Io {
    modified: fn(&Path) -> Option<u64>,
    rename: fn(&Path, &Path) -> std::io::Result<()>,
}

impl Default for Io {
    fn default() -> Io {
        Io {
            modified: modified_ms,
            rename: |from, to| fs::rename(from, to),
        }
    }
}

/// Moves legacy child session files into the archive, a pass at a time. All
/// of it blocks on the filesystem and runs off the state lock.
pub struct Migration {
    home: PathBuf,
    /// Parents of the session files the records named at start.
    dirs: Vec<PathBuf>,
    logged_skips: bool,
    logged_unread: bool,
    /// Kinds of move failure already in the log: one line each.
    logged_failures: HashSet<ErrorKind>,
    io: Io,
    /// Set by a pass that leaves nothing to come back for.
    pub done: bool,
}

enum Outcome {
    Moved,
    /// The filesystem refused: always worth another try.
    Failed(std::io::Error),
    /// `retry`: what stands in the way will pass.
    Skipped {
        retry: bool,
    },
    Gone,
}

impl Migration {
    /// Call before GC evicts records: their `session_file`s are how the
    /// directories are found.
    pub fn discover(home: &Path) -> Migration {
        let records = fs::read_dir(home.join("agents")).into_iter().flatten();
        let named = records
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
            .filter_map(|p| recorded_file(&fs::read(p).ok()?));
        Migration::from_session_files(home, named)
    }

    /// [`Migration::discover`] for a caller that has read the records already:
    /// `named` are their session files.
    pub(super) fn from_session_files(
        home: &Path,
        named: impl Iterator<Item = PathBuf>,
    ) -> Migration {
        let mut dirs: Vec<PathBuf> = fs::read(state_path(home))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        for file in named.filter(|f| child_id_of(f).is_some()) {
            if let Some(parent) = file.parent() {
                dirs.push(parent.to_path_buf());
            }
        }
        dirs.sort();
        dirs.dedup();
        dirs.retain(|d| !same_dir(d, &archive_dir(home)));
        if !dirs.is_empty() {
            write_state(home, &dirs);
        }
        Migration {
            home: home.to_path_buf(),
            dirs,
            logged_skips: false,
            logged_unread: false,
            logged_failures: HashSet::new(),
            io: Io::default(),
            done: false,
        }
    }

    /// Whether there is any directory to move files from.
    pub(crate) fn has_directories(&self) -> bool {
        !self.dirs.is_empty()
    }

    /// Child session files under the known directories. A directory with pi's
    /// per-cwd name stands for the per-cwd directories of its sessions root.
    /// The second value: a directory that is there but could not be read, so
    /// the files are not all of them.
    fn scan(&self) -> (Vec<PathBuf>, Option<(PathBuf, std::io::Error)>) {
        let mut unread = None;
        let mut list = |dir: &Path| {
            let entries: std::io::Result<Vec<fs::DirEntry>> =
                fs::read_dir(dir).and_then(|entries| entries.collect());
            entries.unwrap_or_else(|e| {
                if e.kind() != ErrorKind::NotFound {
                    unread = Some((dir.to_path_buf(), e));
                }
                Vec::new()
            })
        };
        let mut dirs: Vec<PathBuf> = Vec::new();
        let mut roots: HashSet<&Path> = HashSet::new();
        for dir in &self.dirs {
            let per_cwd = is_per_cwd(dir);
            match dir.parent().filter(|_| per_cwd) {
                Some(root) if roots.insert(root) => dirs.extend(
                    list(root)
                        .into_iter()
                        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                        .map(|e| e.path())
                        .filter(|p| is_per_cwd(p)),
                ),
                Some(_) => {}
                None => dirs.push(dir.clone()),
            }
        }
        dirs.sort();
        dirs.dedup();
        let archive = archive_dir(&self.home);
        dirs.retain(|d| !same_dir(d, &archive));
        let files = dirs
            .iter()
            .flat_map(|d| list(d))
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .map(|e| e.path())
            .filter(|p| child_id_of(p).is_some())
            .collect();
        (files, unread)
    }

    /// Move up to `limit` files, looking under the lock at no more than
    /// `EXAMINED_PER_MOVE` times as many: claimed ones are passed over before
    /// that. One candidate per child: the file its agent names, else the
    /// newest.
    pub fn pass(&mut self, hosted: &Hosted, now: u64, limit: usize) -> Pass {
        let claimed = match hosted.claimed_files() {
            Ok(claimed) => claimed,
            Err(e) => {
                crate::lifecycle::log_line(
                    &self.home,
                    &format!("session migration skipped: claimed sessions: {e}"),
                );
                return Pass::default();
            }
        };
        let archive = archive_dir(&self.home);
        // Each mtime read once: sorting must see one answer per file. One
        // that cannot be read sorts first, so no older file of the same child
        // overtakes it.
        let (files, unread) = self.scan();
        let mut scanned: Vec<(u64, PathBuf)> = files
            .into_iter()
            .map(|p| ((self.io.modified)(&p).unwrap_or(u64::MAX), p))
            .collect();
        scanned.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
        let mut by_child: BTreeMap<String, PathBuf> = BTreeMap::new();
        let mut pass = Pass::default();
        for (id, file) in hosted.named_session_files() {
            if child_id_of(&file) == Some(id.as_str())
                && file.parent().is_some_and(|d| !same_dir(d, &archive))
                // Not what a link leads to: the scan takes no link either.
                && fs::symlink_metadata(&file).is_ok_and(|m| m.is_file())
            {
                by_child.insert(id, file);
            }
        }
        for (_, file) in scanned {
            let id = child_id_of(&file).unwrap_or_default().to_string();
            match by_child.get(&id) {
                None => {
                    by_child.insert(id, file);
                }
                Some(chosen) if canonical(chosen) != canonical(&file) => pass.skipped.push(id),
                Some(_) => {}
            }
        }
        let archived: HashSet<String> = fs::read_dir(&archive)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| child_id_of(&e.path()).map(str::to_string))
            .collect();

        let mut again = unread.is_some();
        if let Some((dir, e)) = unread.filter(|_| !self.logged_unread) {
            self.logged_unread = true;
            crate::lifecycle::log_line(
                &self.home,
                &format!(
                    "session migration: cannot read {}: {e} (will retry)",
                    dir.display()
                ),
            );
        }
        // deferred: files that are never moved for another reason than a claim count at every pass | impact: with more of them than one pass examines, the files after them stay where they are | trigger: a report of session files never migrated
        let mut examined = 0;
        for (id, file) in by_child {
            if pass.moved.len() >= limit || examined >= limit.saturating_mul(EXAMINED_PER_MOVE) {
                again = true;
                break;
            }
            let outcome = if archived.contains(&id) || claimed.contains(&canonical(&file)) {
                Outcome::Skipped { retry: false }
            } else {
                examined += 1;
                hosted.archive_session_file(&id, &file, &archive, now, self.io)
            };
            let outcome = match outcome {
                Outcome::Failed(e) if e.kind() == ErrorKind::CrossesDevices => {
                    self.copy_across(hosted, &id, &file, &archive, now)
                }
                other => other,
            };
            match outcome {
                Outcome::Failed(e) => {
                    again = true;
                    pass.skipped.push(id);
                    self.log_failure(&file, &e);
                }
                Outcome::Moved => pass.moved.push(id),
                Outcome::Skipped { retry } => {
                    again |= retry;
                    pass.skipped.push(id);
                }
                Outcome::Gone => {}
            }
        }
        self.done = pass.moved.is_empty() && !again;
        if self.done {
            let _ = fs::remove_file(state_path(&self.home));
        }
        if !pass.moved.is_empty() || (!pass.skipped.is_empty() && !self.logged_skips) {
            self.logged_skips |= !pass.skipped.is_empty();
            crate::lifecycle::log_line(
                &self.home,
                &format!(
                    "session migration: moved {} child session file(s), skipped {}; moved: {}; skipped: {}",
                    pass.moved.len(),
                    pass.skipped.len(),
                    crate::gc::log_ids(&pass.moved),
                    crate::gc::log_ids(&pass.skipped),
                ),
            );
        }
        pass
    }

    fn log_failure(&mut self, file: &Path, error: &std::io::Error) {
        if self.logged_failures.insert(error.kind()) {
            crate::lifecycle::log_line(
                &self.home,
                &format!(
                    "session migration: cannot move {}: {error} (will retry)",
                    file.display()
                ),
            );
        }
    }

    /// The archive is on another device: copy there off the lock, then put the
    /// copy in place if the file is still eligible and unchanged.
    fn copy_across(
        &self,
        hosted: &Hosted,
        id: &str,
        file: &Path,
        archive: &Path,
        now: u64,
    ) -> Outcome {
        let Some(name) = file.file_name() else {
            return Outcome::Gone;
        };
        // Not `.jsonl`: neither a session to open nor one to sweep.
        let temp = archive.join(format!(".{}.copy", name.to_string_lossy()));
        let outcome = match copy_aside(file, &temp) {
            Ok(copied) => hosted.commit_copy(id, file, &temp, copied, archive, now, self.io),
            Err(e) => Outcome::Failed(e),
        };
        let _ = fs::remove_file(&temp);
        outcome
    }
}

/// The length and mtime of the file a copy was made of.
type Stamp = (u64, std::time::SystemTime);

fn stamp_of(file: &Path) -> std::io::Result<Stamp> {
    let meta = fs::metadata(file)?;
    Ok((meta.len(), meta.modified()?))
}

/// A synced private copy of `file` at `temp`, carrying its mtime.
fn copy_aside(file: &Path, temp: &Path) -> std::io::Result<Stamp> {
    let stamp = stamp_of(file)?;
    if let Some(dir) = temp.parent() {
        fs::create_dir_all(dir)?;
    }
    let _ = fs::remove_file(temp);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut out = options.open(temp)?;
    std::io::copy(&mut fs::File::open(file)?, &mut out)?;
    out.set_modified(stamp.1)?;
    out.sync_all()?;
    Ok(stamp)
}

fn same_dir(a: &Path, b: &Path) -> bool {
    a == b || canonical(a) == canonical(b)
}

fn modified_ms(path: &Path) -> Option<u64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let since = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(since.as_millis() as u64)
}

impl Hosted {
    fn named_session_files(&self) -> Vec<(String, PathBuf)> {
        let g = self.inner.lock().unwrap();
        g.agents
            .values()
            .filter_map(|a| Some((a.child_id.clone(), PathBuf::from(a.session_file.as_ref()?))))
            .collect()
    }

    /// Move one child's session file into the archive and repoint its record.
    /// Under the hosted lock, one file a hold: `spawn` marks an agent starting
    /// under it before it looks for the session.
    fn archive_session_file(
        &self,
        id: &str,
        file: &Path,
        archive: &Path,
        now: u64,
        io: Io,
    ) -> Outcome {
        let mut g = self.inner.lock().unwrap();
        let gate = g.gate.clone();
        let Some(_pass) = gate.pass() else {
            return Outcome::Skipped { retry: true };
        };
        let (target, owners) = match eligible(&g, id, file, archive, now, io) {
            Ok(eligible) => eligible,
            Err(outcome) => return outcome,
        };
        match fs::create_dir_all(archive).and_then(|()| (io.rename)(file, &target)) {
            Ok(()) => {
                repoint(&mut g, &owners, &target);
                Outcome::Moved
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Outcome::Gone,
            Err(e) => Outcome::Failed(e),
        }
    }

    /// Put the copy of `file` in its place in the archive and drop the source.
    #[allow(clippy::too_many_arguments)]
    fn commit_copy(
        &self,
        id: &str,
        file: &Path,
        temp: &Path,
        copied: Stamp,
        archive: &Path,
        now: u64,
        io: Io,
    ) -> Outcome {
        let mut g = self.inner.lock().unwrap();
        let gate = g.gate.clone();
        let Some(_pass) = gate.pass() else {
            return Outcome::Skipped { retry: true };
        };
        let (target, owners) = match eligible(&g, id, file, archive, now, io) {
            Ok(eligible) => eligible,
            Err(outcome) => return outcome,
        };
        if stamp_of(file).ok() != Some(copied) {
            return Outcome::Skipped { retry: true };
        }
        // A link never replaces; the rename is for filesystems without links.
        if let Err(e) = fs::hard_link(temp, &target) {
            if target.symlink_metadata().is_ok() {
                return Outcome::Skipped { retry: false };
            }
            if let Err(rename) = fs::rename(temp, &target) {
                let kind = rename.kind();
                return Outcome::Failed(std::io::Error::new(kind, format!("{e}; {rename}")));
            }
        }
        repoint(&mut g, &owners, &target);
        if let Err(e) = fs::remove_file(file) {
            crate::lifecycle::log_line(
                &g.home,
                &format!(
                    "session migration: copied {} but cannot remove it: {e}",
                    file.display()
                ),
            );
        }
        Outcome::Moved
    }
}

/// Where `file` may be moved to now and the children whose records name it,
/// or why not. Asked while the file is still there: a recorded symlink to it
/// no longer resolves once it has moved.
fn eligible(
    g: &super::Inner,
    id: &str,
    file: &Path,
    archive: &Path,
    now: u64,
    io: Io,
) -> Result<(PathBuf, Vec<String>), Outcome> {
    // Moving a link would leave the conversation behind and point records at
    // the link. Looked at under the lock, after the scan.
    if fs::symlink_metadata(file).is_ok_and(|m| !m.is_file()) {
        return Err(Outcome::Skipped { retry: false });
    }
    let real = canonical(file);
    let names = |recorded: &str| canonical(Path::new(recorded)) == real;
    let owners: Vec<String> = g
        .agents
        .values()
        .filter(|a| a.session_file.as_deref().is_some_and(names))
        .map(|a| a.child_id.clone())
        .collect();
    let owns = |a: &super::Agent| a.child_id == id || owners.contains(&a.child_id);
    if g.agents.values().any(|a| owns(a) && a.protected_from_gc()) {
        return Err(Outcome::Skipped { retry: true });
    }
    // A child is being started on it, whatever its name says.
    let starting = g
        .agents
        .values()
        .any(|a| a.pinned.as_deref().is_some_and(|p| canonical(p) == real));
    if starting {
        return Err(Outcome::Skipped { retry: true });
    }
    // By name: the reported path may spell the directory differently.
    let open = g
        .open_files
        .values()
        .any(|o| o.file.file_name() == file.file_name());
    if open {
        return Err(Outcome::Skipped { retry: true });
    }
    if g.claims.holds(file) || g.agents.values().any(|a| owns(a) && a.claimed) {
        return Err(Outcome::Skipped { retry: false });
    }
    // A connected extension that writes no `owner.json` is an old one, and
    // resumes its children by `--session-id` alone.
    let resumed_by_id = g.connected.values().any(|sid| {
        let dir = g.home.join("sessions").join(sid);
        !dir.join("owner.json").exists() && dir.join("agents").join(format!("{id}.json")).exists()
    });
    if resumed_by_id {
        return Err(Outcome::Skipped { retry: true });
    }
    // The agent has moved on to another file: this one is not current.
    let current = g.agents.get(id).and_then(|a| a.session_file.as_deref());
    if current.is_some_and(|c| !names(c) && Path::new(c).exists()) {
        return Err(Outcome::Skipped { retry: false });
    }
    let Some(modified) = (io.modified)(file) else {
        return Err(match file.exists() {
            true => Outcome::Skipped { retry: true },
            false => Outcome::Gone,
        });
    };
    if now.saturating_sub(modified) < QUIET_MS {
        return Err(Outcome::Skipped { retry: true });
    }
    let Some(target) = file.file_name().map(|n| archive.join(n)) else {
        return Err(Outcome::Gone);
    };
    if target.symlink_metadata().is_ok() {
        return Err(Outcome::Skipped { retry: false });
    }
    Ok((target, owners))
}

/// Point the records of `owners` at `target`.
fn repoint(g: &mut super::Inner, owners: &[String], target: &Path) {
    let new = target.to_string_lossy().into_owned();
    let home = g.home.clone();
    for owner in owners {
        let Some(agent) = g.agents.get_mut(owner) else {
            continue;
        };
        let old = agent.session_file.replace(new.clone());
        agent.persist(&home);
        if let Some(old) = old {
            g.by_file.remove(&old);
        }
        g.by_file.insert(new.clone(), owner.clone());
    }
}

#[cfg(test)]
impl Migration {
    /// Make the next pass panic on the first file it reads.
    pub(crate) fn panic_on_next_pass_for_test(&mut self) {
        self.io.modified = |_| panic!("injected migration panic");
    }
}

#[cfg(test)]
mod tests {
    use super::super::start::{decide, Conversation, Facts};
    use super::*;
    use std::time::{Duration, SystemTime};

    const HOUR: u64 = 3_600_000;

    /// A home with control records whose sessions sit in pi's default
    /// per-cwd directories.
    struct Legacy {
        home: PathBuf,
        /// `<pi agent dir>/sessions`.
        root: PathBuf,
    }

    impl Legacy {
        fn new(tag: &str) -> Legacy {
            let home = temp(tag);
            let root = home.join("pi/sessions");
            fs::create_dir_all(home.join("agents")).unwrap();
            fs::create_dir_all(root.join("--w-a--")).unwrap();
            fs::create_dir_all(root.join("--w-b--")).unwrap();
            Legacy { home, root }
        }

        /// A session file last written two hours ago.
        fn file(&self, dir: &str, name: &str) -> PathBuf {
            let path = self.root.join(dir).join(name);
            fs::write(&path, format!("conversation {name}")).unwrap();
            touch(&path, 2 * HOUR);
            path
        }

        fn child(&self, id: &str) -> PathBuf {
            let file = self.file("--w-a--", &format!("2026-01-01_{id}.jsonl"));
            self.record(id, &file);
            file
        }

        fn record(&self, id: &str, session_file: &Path) {
            let record = serde_json::json!({
                "child_id": id, "parent_session": "s1", "run_id": "r1", "name": "n",
                "token": "t", "argv": ["pi"], "cwd": "/w/a", "env": {},
                "residency": "parked", "activity": "idle", "driver": "parent",
                "session_file": session_file, "pi_session_id": id,
                "cache_expires_at": null, "last_text": "",
            });
            let path = self.home.join(format!("agents/{id}.json"));
            fs::write(path, record.to_string()).unwrap();
        }

        fn recorded(&self, id: &str) -> String {
            let path = self.home.join(format!("agents/{id}.json"));
            let v: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            v["session_file"].as_str().unwrap().to_string()
        }

        fn load(&self) -> Hosted {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            Hosted::new(self.home.clone(), tx)
        }

        fn archived(&self, file: &Path) -> PathBuf {
            archive_dir(&self.home).join(file.file_name().unwrap())
        }

        fn assert_moved(&self, file: &Path) {
            let name = file.file_name().unwrap().to_str().unwrap();
            assert!(!file.exists(), "{name} still in place");
            let bytes = fs::read_to_string(self.archived(file)).unwrap();
            assert_eq!(bytes, format!("conversation {name}"));
        }

        fn assert_untouched(&self, file: &Path) {
            assert!(file.exists(), "{}", file.display());
            assert!(!self.archived(file).exists(), "{}", file.display());
        }
    }

    impl Drop for Legacy {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.home);
        }
    }

    fn touch(path: &Path, age_ms: u64) {
        let at = SystemTime::now() - Duration::from_millis(age_ms);
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(at).unwrap();
    }

    fn pass(migration: &mut Migration, hosted: &Hosted) -> Pass {
        migration.pass(hosted, crate::proto::now_ms(), 1_000)
    }

    fn session_file(hosted: &Hosted, id: &str) -> Option<String> {
        hosted.inner.lock().unwrap().agents[id].session_file.clone()
    }

    #[test]
    fn a_parked_child_moves_with_its_record_once() {
        let legacy = Legacy::new("parked");
        let old = legacy.child("ch_0000000a");
        let hosted = legacy.load();
        let mut migration = Migration::discover(&legacy.home);

        assert_eq!(pass(&mut migration, &hosted).moved, ["ch_0000000a"]);

        legacy.assert_moved(&old);
        let new = legacy.archived(&old).to_string_lossy().into_owned();
        assert_eq!(session_file(&hosted, "ch_0000000a"), Some(new.clone()));
        assert_eq!(legacy.recorded("ch_0000000a"), new);
        {
            let g = hosted.inner.lock().unwrap();
            assert_eq!(g.by_file.get(&new).map(String::as_str), Some("ch_0000000a"));
            assert_eq!(g.by_file.len(), 1);
        }
        let again = pass(&mut migration, &hosted);
        assert!(
            again.moved.is_empty() && again.skipped.is_empty(),
            "{again:?}"
        );
        assert!(migration.done);
    }

    #[test]
    fn a_child_that_may_be_using_its_file_keeps_it() {
        let legacy = Legacy::new("busy");
        let warm = legacy.child("ch_0000000b");
        let claimed = legacy.child("ch_0000000c");
        let recent = legacy.child("ch_0000000d");
        touch(&recent, HOUR / 2);
        let hosted = legacy.load();
        hosted
            .inner
            .lock()
            .unwrap()
            .agents
            .get_mut("ch_0000000b")
            .unwrap()
            .residency = "warm".into();
        let claimed_file = claimed.to_string_lossy().into_owned();
        hosted.claim_owner(1, "owner", Some(&claimed_file)).unwrap();
        let mut migration = Migration::discover(&legacy.home);

        let first = pass(&mut migration, &hosted);

        assert!(first.moved.is_empty(), "{first:?}");
        assert_eq!(first.skipped.len(), 3, "{first:?}");
        assert!(!migration.done);
        for (id, file) in [
            ("ch_0000000b", &warm),
            ("ch_0000000c", &claimed),
            ("ch_0000000d", &recent),
        ] {
            legacy.assert_untouched(file);
            assert_eq!(legacy.recorded(id), file.to_string_lossy());
        }
        touch(&recent, 2 * HOUR);
        assert_eq!(pass(&mut migration, &hosted).moved, ["ch_0000000d"]);
        legacy.assert_moved(&recent);
    }

    /// An interactive pi may still have a claimed file open: it appends by
    /// path, and a restart forgets the claim's `driver`.
    #[test]
    fn a_claimed_child_keeps_its_file_across_restarts() {
        let legacy = Legacy::new("claimed");
        let file = legacy.child("ch_0000000c");
        let claimed_file = file.to_string_lossy().into_owned();
        let owner = legacy.load();
        owner.claim_owner(1, "owner", Some(&claimed_file)).unwrap();
        drop(owner);
        for _ in 0..2 {
            let hosted = legacy.load();
            let mut migration = Migration::discover(&legacy.home);
            let done = pass(&mut migration, &hosted);
            assert!(done.moved.is_empty(), "{done:?}");
            assert!(migration.done);
            legacy.assert_untouched(&file);
        }
    }

    /// `ch_0000000b` records the file the scan finds, named for another
    /// child, through a symlink to the sessions root.
    #[cfg(unix)]
    fn recorded_through_a_link(legacy: &Legacy) -> (PathBuf, Hosted, Migration) {
        let name = "2026-01-01_ch_0000000a.jsonl";
        let file = legacy.file("--w-a--", name);
        let alias = legacy.home.join("alias");
        std::os::unix::fs::symlink(&legacy.root, &alias).unwrap();
        legacy.record("ch_0000000b", &alias.join("--w-a--").join(name));
        let hosted = legacy.load();
        // Only the real spelling of the directory is known to the migration.
        fs::remove_file(state_path(&legacy.home)).unwrap();
        let migration = Migration::from_session_files(&legacy.home, [file.clone()].into_iter());
        (file, hosted, migration)
    }

    #[cfg(unix)]
    #[test]
    fn a_busy_child_keeps_its_file_however_its_record_spells_it() {
        let legacy = Legacy::new("link-busy");
        let (file, hosted, mut migration) = recorded_through_a_link(&legacy);
        hosted
            .inner
            .lock()
            .unwrap()
            .agents
            .get_mut("ch_0000000b")
            .unwrap()
            .residency = "warm".into();

        let first = pass(&mut migration, &hosted);

        assert!(first.moved.is_empty(), "{first:?}");
        legacy.assert_untouched(&file);
    }

    #[cfg(unix)]
    #[test]
    fn a_moved_file_is_repointed_however_its_record_spelled_it() {
        let legacy = Legacy::new("link-moved");
        let (file, hosted, mut migration) = recorded_through_a_link(&legacy);

        assert_eq!(pass(&mut migration, &hosted).moved, ["ch_0000000a"]);

        let new = legacy.archived(&file).to_string_lossy().into_owned();
        assert_eq!(session_file(&hosted, "ch_0000000b"), Some(new.clone()));
        assert_eq!(legacy.recorded("ch_0000000b"), new);
        let g = hosted.inner.lock().unwrap();
        assert_eq!(g.by_file.get(&new).map(String::as_str), Some("ch_0000000b"));
        assert_eq!(g.by_file.len(), 1, "{:?}", g.by_file);
    }

    /// pi appends by path, claim or no claim: what a connected session has
    /// open stays, whether a record names it or only the scan finds it.
    #[test]
    fn a_file_a_connected_session_has_open_stays() {
        let legacy = Legacy::new("open");
        let recorded = legacy.child("ch_0000000a");
        let unrecorded = legacy.file("--w-b--", "2026-01-01_ch_0000000e.jsonl");
        let hosted = legacy.load();
        hosted.session_opened(7, &recorded.to_string_lossy());
        hosted.session_opened(8, &unrecorded.to_string_lossy());
        let mut migration = Migration::discover(&legacy.home);

        let first = pass(&mut migration, &hosted);

        assert!(first.moved.is_empty(), "{first:?}");
        assert!(!migration.done);
        legacy.assert_untouched(&recorded);
        legacy.assert_untouched(&unrecorded);
        hosted.drop_conn(7);
        hosted.drop_conn(8);
        assert_eq!(pass(&mut migration, &hosted).moved.len(), 2);
        legacy.assert_moved(&recorded);
        legacy.assert_moved(&unrecorded);
    }

    /// What a pass looks at is bounded, not only what it moves.
    #[test]
    fn a_pass_examines_a_bounded_number_of_files() {
        let legacy = Legacy::new("examined");
        let kept: Vec<PathBuf> = (0..EXAMINED_PER_MOVE)
            .map(|n| legacy.child(&format!("ch_{n:08x}")))
            .collect();
        let beyond = legacy.child("ch_ffffffff");
        let hosted = legacy.load();
        for (conn, file) in kept.iter().enumerate() {
            hosted.session_opened(conn as u64, &file.to_string_lossy());
        }
        let mut migration = Migration::discover(&legacy.home);
        let now = crate::proto::now_ms();

        let first = migration.pass(&hosted, now, 1);

        assert!(first.moved.is_empty(), "{first:?}");
        assert!(!migration.done);
        legacy.assert_untouched(&beyond);
    }

    #[test]
    fn unrecorded_child_files_move_and_other_files_stay() {
        let legacy = Legacy::new("scan");
        legacy.child("ch_0000000a");
        let unrecorded = legacy.file("--w-b--", "2026-01-01_ch_0000000e.jsonl");
        let others = [
            "2026-01-01_0199aaaa-bbbb-cccc-dddd-eeeeffff0000.jsonl",
            "2026-01-01_ch_0000000.jsonl",
            "2026-01-01_ch_0000000F.jsonl",
            "2026-01-01-ch_0000000f.jsonl",
            "2026-01-01_ch_0000000f.jsonl.bak",
        ]
        .map(|name| legacy.file("--w-b--", name));
        let hosted = legacy.load();
        let mut migration = Migration::discover(&legacy.home);

        // A bounded pass leaves the rest for the next one.
        let now = crate::proto::now_ms();
        assert_eq!(migration.pass(&hosted, now, 1).moved.len(), 1);
        assert!(!migration.done);
        assert_eq!(migration.pass(&hosted, now, 1).moved.len(), 1);

        legacy.assert_moved(&unrecorded);
        for file in &others {
            legacy.assert_untouched(file);
        }
        assert!(
            legacy.root.join("--w-a--").is_dir(),
            "emptied, left in place"
        );
    }

    #[test]
    fn a_name_or_id_already_archived_is_not_disturbed() {
        let legacy = Legacy::new("taken");
        let same_name = legacy.child("ch_0000000a");
        let same_id = legacy.child("ch_0000000b");
        let archive = archive_dir(&legacy.home);
        fs::create_dir_all(&archive).unwrap();
        fs::write(legacy.archived(&same_name), "newer").unwrap();
        fs::write(archive.join("2026-02-02_ch_0000000b.jsonl"), "newer").unwrap();
        let hosted = legacy.load();
        let mut migration = Migration::discover(&legacy.home);

        let done = pass(&mut migration, &hosted);

        assert!(done.moved.is_empty(), "{done:?}");
        assert_eq!(done.skipped.len(), 2);
        assert!(migration.done, "nothing to come back for");
        assert_eq!(
            fs::read_to_string(legacy.archived(&same_name)).unwrap(),
            "newer"
        );
        assert!(same_name.exists() && same_id.exists());
        assert!(!legacy.archived(&same_id).exists());
    }

    /// An older file of the same child must not reach the archive ahead of the
    /// current one: a resume by id would open it.
    #[test]
    fn a_stale_duplicate_never_overtakes_the_current_file() {
        let legacy = Legacy::new("duplicate");
        let current = legacy.child("ch_0000000a");
        touch(&current, HOUR / 2);
        let stale = legacy.file("--w-b--", "2025-01-01_ch_0000000a.jsonl");
        let hosted = legacy.load();
        let mut migration = Migration::discover(&legacy.home);

        assert!(pass(&mut migration, &hosted).moved.is_empty());
        legacy.assert_untouched(&current);
        legacy.assert_untouched(&stale);
        touch(&current, 2 * HOUR);
        assert_eq!(pass(&mut migration, &hosted).moved, ["ch_0000000a"]);
        legacy.assert_moved(&current);
        legacy.assert_untouched(&stale);
    }

    /// Records are evicted from the first start on; a restart in mid-migration
    /// still knows where to look.
    #[test]
    fn a_restart_after_the_records_are_gone_still_migrates() {
        let legacy = Legacy::new("restart");
        legacy.child("ch_0000000a");
        let other = legacy.file("--w-b--", "2026-01-01_ch_0000000e.jsonl");
        Migration::discover(&legacy.home);
        fs::remove_file(legacy.home.join("agents/ch_0000000a.json")).unwrap();

        let mut migration = Migration::discover(&legacy.home);
        assert_eq!(pass(&mut migration, &legacy.load()).moved.len(), 2);
        legacy.assert_moved(&other);
    }

    #[test]
    fn load_repoints_a_record_whose_file_was_already_moved() {
        let legacy = Legacy::new("repoint");
        let old = legacy.child("ch_0000000a");
        let kept = legacy.child("ch_0000000b");
        // Renamed, then the daemon died before it persisted the record.
        fs::create_dir_all(archive_dir(&legacy.home)).unwrap();
        fs::rename(&old, legacy.archived(&old)).unwrap();

        let hosted = legacy.load();

        let new = legacy.archived(&old).to_string_lossy().into_owned();
        assert_eq!(session_file(&hosted, "ch_0000000a"), Some(new.clone()));
        assert_eq!(legacy.recorded("ch_0000000a"), new);
        assert_eq!(legacy.recorded("ch_0000000b"), kept.to_string_lossy());
    }

    #[test]
    fn a_file_whose_mtime_cannot_be_read_waits_and_the_pass_goes_on() {
        let legacy = Legacy::new("no-mtime");
        let unreadable = legacy.child("ch_0000000a");
        let other = legacy.child("ch_0000000b");
        let hosted = legacy.load();
        let mut migration = Migration::discover(&legacy.home);
        migration.io.modified = |p| {
            let hidden = p.to_string_lossy().ends_with("ch_0000000a.jsonl");
            (!hidden).then(|| modified_ms(p)).flatten()
        };

        let first = pass(&mut migration, &hosted);

        assert_eq!(first.moved, ["ch_0000000b"]);
        assert_eq!(first.skipped, ["ch_0000000a"]);
        legacy.assert_moved(&other);
        legacy.assert_untouched(&unreadable);
        assert!(pass(&mut migration, &hosted).moved.is_empty());
        assert!(!migration.done, "the file is still there");
        migration.io = Io::default();
        assert_eq!(pass(&mut migration, &hosted).moved, ["ch_0000000a"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_on_another_device_is_copied_whole() {
        use std::os::unix::fs::PermissionsExt;
        let legacy = Legacy::new("exdev");
        let old = legacy.child("ch_0000000a");
        let written = fs::metadata(&old).unwrap().modified().unwrap();
        let hosted = legacy.load();
        let mut migration = Migration::discover(&legacy.home);
        migration.io.rename = |_, _| Err(std::io::Error::from_raw_os_error(libc::EXDEV));

        assert_eq!(pass(&mut migration, &hosted).moved, ["ch_0000000a"]);

        legacy.assert_moved(&old);
        let new = legacy.archived(&old);
        let meta = fs::metadata(&new).unwrap();
        assert_eq!(meta.modified().unwrap(), written);
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(legacy.recorded("ch_0000000a"), new.to_string_lossy());
        assert_eq!(fs::read_dir(archive_dir(&legacy.home)).unwrap().count(), 1);
    }

    #[test]
    fn a_failed_rename_is_retried_and_keeps_the_state() {
        let legacy = Legacy::new("rename-fails");
        let old = legacy.child("ch_0000000a");
        let hosted = legacy.load();
        let mut migration = Migration::discover(&legacy.home);
        migration.io.rename = |_, _| Err(std::io::ErrorKind::PermissionDenied.into());

        let first = pass(&mut migration, &hosted);

        assert!(first.moved.is_empty(), "{first:?}");
        legacy.assert_untouched(&old);
        assert!(!migration.done);
        assert!(state_path(&legacy.home).exists());
        let log = fs::read_to_string(legacy.home.join("manager.log")).unwrap();
        assert!(log.contains("permission denied"), "{log}");

        let mut migration = Migration::discover(&legacy.home);
        assert_eq!(pass(&mut migration, &hosted).moved, ["ch_0000000a"]);
        legacy.assert_moved(&old);
    }

    /// Only pi's per-cwd directories are its sessions; the rest of the root
    /// is someone else's.
    /// "Nothing found" in a directory that cannot be read retires nothing.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_directory_keeps_the_migration_for_a_later_pass() {
        use std::os::unix::fs::PermissionsExt;
        let legacy = Legacy::new("unreadable");
        let file = legacy.child("ch_0000000a");
        let mut migration = Migration::discover(&legacy.home);
        fs::remove_file(legacy.home.join("agents/ch_0000000a.json")).unwrap();
        let hosted = legacy.load();
        let mode = |dir: &Path, mode: u32| {
            fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
        };

        // The sessions root, then the one directory under it.
        for dir in [legacy.root.clone(), legacy.root.join("--w-a--")] {
            mode(&dir, 0o000);
            let blocked = pass(&mut migration, &hosted);
            mode(&dir, 0o755);
            assert!(blocked.moved.is_empty());
            assert!(!migration.done, "{}", dir.display());
            assert!(state_path(&legacy.home).exists(), "{}", dir.display());
            legacy.assert_untouched(&file);
        }
        let log = fs::read_to_string(legacy.home.join("manager.log")).unwrap();
        assert!(log.contains("cannot read"), "{log}");

        assert_eq!(pass(&mut migration, &hosted).moved, ["ch_0000000a"]);
        legacy.assert_moved(&file);
    }

    #[test]
    fn a_sibling_that_is_not_a_per_cwd_directory_is_not_scanned() {
        let legacy = Legacy::new("siblings");
        legacy.child("ch_0000000a");
        fs::create_dir_all(legacy.root.join("backups")).unwrap();
        let elsewhere = legacy.file("backups", "2026-01-01_ch_0000000e.jsonl");
        let sibling = legacy.file("--w-b--", "2026-01-01_ch_0000000f.jsonl");
        let hosted = legacy.load();
        let mut migration = Migration::discover(&legacy.home);

        assert_eq!(
            pass(&mut migration, &hosted).moved,
            ["ch_0000000a", "ch_0000000f"]
        );
        legacy.assert_moved(&sibling);
        legacy.assert_untouched(&elsewhere);
    }

    /// Records are gone; the directories the migration knows are not.
    #[test]
    fn a_users_pi_claims_a_legacy_child_file_it_opens() {
        let legacy = Legacy::new("late-claim");
        legacy.child("ch_0000000a");
        let mine = legacy.file("--w-b--", "2026-01-01_ch_0000000e.jsonl");
        let other = legacy.file("--w-b--", "2026-01-01_ch_0000000f.jsonl");
        Migration::discover(&legacy.home);
        fs::remove_file(legacy.home.join("agents/ch_0000000a.json")).unwrap();
        let hosted = legacy.load();

        hosted.open_session(7, &mine.to_string_lossy(), false, Some("user"));
        hosted.drop_conn(7);
        let mut migration = Migration::discover(&legacy.home);
        pass(&mut migration, &hosted);

        legacy.assert_untouched(&mine);
        legacy.assert_moved(&other);
    }

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pi-famulus-migrate-{tag}-{}-{}",
            std::process::id(),
            crate::proto::now_ms()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    /// An `agent_spawn` of an older extension for a child that had a turn if
    /// a file is on record.
    fn start_argv(
        archive: &Path,
        argv: Vec<String>,
        recorded: Option<&str>,
        named: Option<&str>,
    ) -> Result<Vec<String>, String> {
        let asked = session_file_of(&argv);
        let facts = Facts {
            cwd: "/w",
            archive,
            had_turn: recorded.is_some(),
            recorded,
            named,
            argv_named: asked.as_deref(),
            requested: true,
        };
        let plan = decide(Conversation::Unsaid, &facts).map_err(|e| e.message)?;
        Ok(session_argv(argv, &plan, archive, "ch_0000000a"))
    }

    #[test]
    fn a_session_is_opened_by_path_or_not_at_all() {
        let home = temp("argv");
        let archive = archive_dir(&home);
        fs::create_dir_all(&archive).unwrap();
        fs::create_dir_all(home.join("old")).unwrap();
        let path = |p: PathBuf| p.to_string_lossy().into_owned();
        let moved = path(archive.join("2026-01-01_ch_0000000a.jsonl"));
        fs::write(&moved, "{}").unwrap();
        let gone = path(home.join("old/2026-01-01_ch_0000000a.jsonl"));
        let nowhere = path(home.join("old/2025-01-01_ch_0000000a.jsonl"));
        let here = path(home.join("old/here.jsonl"));
        fs::write(&here, "{}").unwrap();
        let run = |parts: &[&str], recorded: Option<&str>| {
            start_argv(&archive, argv(parts), recorded, None)
        };
        let as_sent = |parts: &[&str]| assert_eq!(run(parts, None), Ok(argv(parts)));

        // A launch, whatever the archive holds under the id.
        as_sent(&["pi", "--session-dir", "/d", "--session-id", "ch_0000000a"]);
        as_sent(&["pi", "--session-id=ch_0000000a"]);
        as_sent(&["pi", "--session", &here, "--name", "n"]);
        // What follows `--` is not a flag.
        as_sent(&["pi", "--", "--session", &nowhere]);

        let by_path = argv(&["pi", "--session", &moved, "--name", "n"]);
        for parts in [
            &["pi", "--session", &gone, "--name", "n"][..],
            &["pi", &format!("--session={gone}"), "--name", "n"],
        ] {
            assert_eq!(run(parts, None), Ok(by_path.clone()), "{parts:?}");
        }
        for parts in [
            &["pi", "--session", &nowhere][..],
            &["pi", &format!("--session={nowhere}")],
        ] {
            assert!(run(parts, None).is_err(), "{parts:?}");
        }

        // The record's file wins over what the request names.
        let by_id = [
            "pi",
            "--session-dir=/d",
            "--session-id",
            "ch_0000000a",
            "--name",
            "n",
        ];
        assert_eq!(run(&by_id, Some(&gone)), Ok(by_path));
        // Never over another conversation that is there, too.
        assert!(run(&["pi", "--session", &moved], Some(&here)).is_err());
        assert_eq!(
            run(&["pi", "--session", &nowhere], Some(&here)),
            Ok(argv(&["pi", "--session", &here]))
        );
        assert_eq!(
            run(&["pi", "--", "--session-id", "x"], Some(&here)),
            Ok(argv(&["pi", "--session", &here, "--", "--session-id", "x"]))
        );
        assert!(run(&by_id, Some(&nowhere)).is_err());
        let _ = fs::remove_dir_all(&home);
    }

    /// Only what follows pi's `--mode` is pi's; a wrapper stays as sent.
    #[test]
    fn a_wrapper_before_mode_is_left_alone() {
        let home = temp("wrapper");
        let archive = archive_dir(&home);
        fs::create_dir_all(&archive).unwrap();
        let path = |p: PathBuf| p.to_string_lossy().into_owned();
        let a = path(home.join("a.jsonl"));
        let moved = path(archive.join("b.jsonl"));
        fs::write(&a, "{}").unwrap();
        fs::write(&moved, "{}").unwrap();
        let gone = path(home.join("old/b.jsonl"));
        let wrap = |rest: &[&str]| {
            let mut all = argv(&["/usr/bin/env", "--session-dir", "w", "--", "pi"]);
            all.extend(argv(rest));
            all
        };
        let run =
            |rest: &[&str], named: Option<&str>| start_argv(&archive, wrap(rest), None, named);

        let launch = ["--mode", "rpc", "--session-id", "x"];
        assert_eq!(run(&launch, None), Ok(wrap(&launch)));
        assert_eq!(
            run(&["--mode", "rpc", &format!("--session={gone}")], None),
            Ok(wrap(&["--mode", "rpc", "--session", &moved]))
        );
        let others = [
            "--mode=rpc",
            "--name",
            "n",
            "--session-dir=/d",
            "--session",
            &moved,
            "--",
            "--session",
            "kept",
        ];
        assert_eq!(
            run(&others, Some(&a)),
            Ok(wrap(&[
                "--mode=rpc",
                "--session",
                &a,
                "--name",
                "n",
                "--",
                "--session",
                "kept",
            ]))
        );
        let _ = fs::remove_dir_all(&home);
    }

    /// pi opened a link to a file that was not there yet.
    #[cfg(unix)]
    #[test]
    fn a_file_opened_through_a_dangling_link_stays() {
        let legacy = Legacy::new("dangling");
        let name = "2026-01-01_ch_0000000a.jsonl";
        let target = legacy.root.join("--w-a--").join(name);
        let alias = legacy.home.join("favorite.jsonl");
        std::os::unix::fs::symlink(&target, &alias).unwrap();
        let hosted = legacy.load();
        hosted.session_opened(7, &alias.to_string_lossy());
        let file = legacy.file("--w-a--", name);
        let mut migration = Migration::from_session_files(&legacy.home, [file.clone()].into_iter());

        assert!(pass(&mut migration, &hosted).moved.is_empty());

        legacy.assert_untouched(&file);
    }

    /// A record names a link to the conversation another record names: the
    /// link is not the conversation, and neither record is repointed.
    #[cfg(unix)]
    #[test]
    fn a_recorded_link_is_not_moved_in_place_of_its_file() {
        let legacy = Legacy::new("recorded-link");
        let actual = legacy.file("--w-a--", "actual.jsonl");
        let link = actual.with_file_name("2026-01-01_ch_0000000a.jsonl");
        std::os::unix::fs::symlink("actual.jsonl", &link).unwrap();
        legacy.record("ch_0000000a", &link);
        legacy.record("ch_0000000b", &actual);
        let hosted = legacy.load();
        let mut migration = Migration::discover(&legacy.home);

        assert!(pass(&mut migration, &hosted).moved.is_empty());

        assert_eq!(legacy.recorded("ch_0000000a"), link.to_string_lossy());
        assert_eq!(legacy.recorded("ch_0000000b"), actual.to_string_lossy());
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("actual.jsonl"));
        legacy.assert_untouched(&actual);
    }

    /// One file under two spellings of its directory is one candidate.
    #[cfg(unix)]
    #[test]
    fn a_file_recorded_through_a_linked_directory_is_not_also_skipped() {
        let legacy = Legacy::new("two-spellings");
        let name = "2026-01-01_ch_0000000a.jsonl";
        let file = legacy.file("--w-a--", name);
        let alias = legacy.home.join("alias");
        std::os::unix::fs::symlink(&legacy.root, &alias).unwrap();
        legacy.record("ch_0000000a", &alias.join("--w-a--").join(name));
        let hosted = legacy.load();
        fs::remove_file(state_path(&legacy.home)).unwrap();
        let mut migration = Migration::from_session_files(&legacy.home, [file.clone()].into_iter());

        let done = pass(&mut migration, &hosted);

        assert_eq!(done.moved, ["ch_0000000a"]);
        assert!(done.skipped.is_empty(), "{done:?}");
    }

    /// Before the archive is there, a home spelled through a link still has
    /// the same archive.
    #[cfg(unix)]
    #[test]
    fn a_new_file_in_the_archive_is_a_childs_however_the_home_is_spelled() {
        let base = temp("spelled");
        let home = base.join("home");
        fs::create_dir_all(&home).unwrap();
        let alias = base.join("alias");
        std::os::unix::fs::symlink(&home, &alias).unwrap();

        let new = archive_dir(&home).join("new.jsonl");

        assert!(is_child_session(&alias, &new));
        let _ = fs::remove_dir_all(&base);
    }

    /// A start may name a file that carries another child's name.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_file_a_child_is_starting_on_stays() {
        let legacy = Legacy::new("starting");
        let file = legacy.file("--w-a--", "2026-01-01_ch_0000000a.jsonl");
        let hosted = legacy.load();
        let argv = ["/bin/sh", "-c", "exec cat >/dev/null"].map(String::from);
        let starting = tokio::spawn({
            let hosted = hosted.clone();
            let named = file.to_string_lossy().into_owned();
            async move {
                hosted
                    .spawn(
                        "s1",
                        "ch_0000000b",
                        "r",
                        "n",
                        argv.to_vec(),
                        Some(named),
                        "/".into(),
                        std::collections::HashMap::new(),
                        crate::hosted::Conversation::Unsaid,
                    )
                    .await
            }
        });
        while !hosted.all_ids().contains("ch_0000000b") {
            tokio::task::yield_now().await;
        }
        let mut migration = Migration::from_session_files(&legacy.home, [file.clone()].into_iter());

        let done = pass(&mut migration, &hosted);
        hosted.park("ch_0000000b", "test").unwrap();
        assert!(starting.await.unwrap().is_err());

        assert!(done.moved.is_empty(), "{done:?}");
        legacy.assert_untouched(&file);
    }

    /// An extension without `owner.json` resumes by `--session-id` alone and
    /// would find nothing once the file had moved.
    #[test]
    fn a_connected_old_extensions_children_keep_their_files() {
        let legacy = Legacy::new("old-extension");
        let mine = legacy.file("--w-a--", "2026-01-01_ch_0000000a.jsonl");
        let other = legacy.child("ch_0000000b");
        let session = legacy.home.join("sessions/s1");
        fs::create_dir_all(session.join("agents")).unwrap();
        fs::write(session.join("agents/ch_0000000a.json"), "{}").unwrap();
        let hosted = legacy.load();
        hosted.session_connected(7, "s1");
        let mut migration = Migration::discover(&legacy.home);

        assert_eq!(pass(&mut migration, &hosted).moved, ["ch_0000000b"]);
        legacy.assert_moved(&other);
        legacy.assert_untouched(&mine);
        assert!(!migration.done);

        fs::write(session.join("owner.json"), "{}").unwrap();
        assert_eq!(pass(&mut migration, &hosted).moved, ["ch_0000000a"]);
        legacy.assert_moved(&mine);

        let later = legacy.file("--w-a--", "2026-01-02_ch_0000000c.jsonl");
        fs::remove_file(session.join("owner.json")).unwrap();
        fs::write(session.join("agents/ch_0000000c.json"), "{}").unwrap();
        let mut migration = Migration::discover(&legacy.home);
        migration.dirs = vec![legacy.root.join("--w-a--")];
        assert!(pass(&mut migration, &hosted).moved.is_empty());
        hosted.drop_conn(7);
        assert_eq!(pass(&mut migration, &hosted).moved, ["ch_0000000c"]);
        legacy.assert_moved(&later);
    }
}
