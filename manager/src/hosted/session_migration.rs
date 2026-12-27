//! Hosted-child Pi session files. Children started before `--session-dir` have
//! theirs in pi's default per-cwd directories; they belong in
//! `<home>/agents/sessions/`.
//!
//! A move is a plain `rename`, never over an existing file, and never of a file
//! that may be in use: the record is persisted after it, and `load()` repairs
//! one a crash left behind.

use super::Hosted;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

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

/// The newest archived session file of child `id` (`<timestamp>_<id>.jsonl`).
fn archived_file(archive: &Path, id: &str) -> Option<PathBuf> {
    let suffix = format!("_{id}.jsonl");
    fs::read_dir(archive)
        .ok()?
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(&suffix))
        .map(|e| e.path())
        .max_by_key(|p| modified_ms(p))
}

/// Start a child on its archived session by naming the file. By id, pi would
/// also match the directory recorded in the file and, spawned elsewhere, start
/// an empty session.
///
/// `--session-id X` becomes `--session <file>` and `--session-dir` goes, when
/// the archive holds X. `--session <path>` that is gone follows the file there.
/// Anything else, a new child included, is left as sent. `cwd` resolves a
/// relative path.
pub fn normalize_argv(mut argv: Vec<String>, cwd: &str, archive: &Path) -> Vec<String> {
    let value_of = |flag: &str, argv: &[String]| {
        argv.iter()
            .position(|a| a == flag)
            .filter(|i| i + 1 < argv.len())
            .map(|i| i + 1)
    };
    let drop_flag = |flag: &str, argv: &mut Vec<String>| {
        if let Some(at) = value_of(flag, argv) {
            argv.drain(at - 1..=at);
        }
    };
    if let Some(at) = value_of("--session", &argv) {
        let path = Path::new(cwd).join(&argv[at]);
        if path.exists() {
            return argv;
        }
        let moved = path
            .file_name()
            .map(|name| archive.join(name))
            .filter(|m| m.exists())
            .or_else(|| archived_file(archive, child_id_of(&path)?));
        if let Some(moved) = moved {
            argv[at] = moved.to_string_lossy().into_owned();
            drop_flag("--session-dir", &mut argv);
            drop_flag("--session-id", &mut argv);
        }
    } else if let Some(at) = value_of("--session-id", &argv) {
        if let Some(file) = archived_file(archive, &argv[at]) {
            let file = file.to_string_lossy().into_owned();
            argv.splice(at - 1..=at, ["--session".to_string(), file]);
            drop_flag("--session-dir", &mut argv);
        }
    }
    argv
}

/// What one pass did, by child id.
#[derive(Debug, Default)]
pub struct Pass {
    pub moved: Vec<String>,
    pub skipped: Vec<String>,
}

/// Moves legacy child session files into the archive, a pass at a time. All
/// of it blocks on the filesystem and runs off the state lock.
pub struct Migration {
    home: PathBuf,
    /// Parents of the session files the records named at start.
    dirs: Vec<PathBuf>,
    logged_skips: bool,
    /// Set by a pass that leaves nothing to come back for.
    pub done: bool,
}

enum Outcome {
    Moved,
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
        #[derive(serde::Deserialize)]
        struct Record {
            session_file: Option<PathBuf>,
        }
        let mut dirs: Vec<PathBuf> = fs::read(state_path(home))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let records = fs::read_dir(home.join("agents")).into_iter().flatten();
        for path in records.flatten().map(|e| e.path()) {
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let file = fs::read(&path)
                .ok()
                .and_then(|b| serde_json::from_slice::<Record>(&b).ok())
                .and_then(|r| r.session_file);
            let parent = file.as_deref().filter(|f| child_id_of(f).is_some());
            if let Some(parent) = parent.and_then(Path::parent) {
                dirs.push(parent.to_path_buf());
            }
        }
        dirs.sort();
        dirs.dedup();
        dirs.retain(|d| !same_dir(d, &archive_dir(home)));
        if !dirs.is_empty() {
            let bytes = serde_json::to_vec(&dirs).unwrap_or_default();
            let _ = fs::write(state_path(home), bytes);
        }
        Migration {
            home: home.to_path_buf(),
            dirs,
            logged_skips: false,
            done: false,
        }
    }

    /// Child session files under the known directories. A directory with pi's
    /// per-cwd name stands for its whole sessions root.
    fn scan(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = Vec::new();
        let mut roots: HashSet<&Path> = HashSet::new();
        for dir in &self.dirs {
            let per_cwd = dir
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.len() >= 4 && n.starts_with("--") && n.ends_with("--"));
            match dir.parent().filter(|_| per_cwd) {
                Some(root) if roots.insert(root) => dirs.extend(
                    fs::read_dir(root)
                        .into_iter()
                        .flatten()
                        .flatten()
                        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                        .map(|e| e.path()),
                ),
                Some(_) => {}
                None => dirs.push(dir.clone()),
            }
        }
        dirs.sort();
        dirs.dedup();
        let archive = archive_dir(&self.home);
        dirs.retain(|d| !same_dir(d, &archive));
        dirs.iter()
            .flat_map(|d| fs::read_dir(d).into_iter().flatten().flatten())
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .map(|e| e.path())
            .filter(|p| child_id_of(p).is_some())
            .collect()
    }

    /// Move up to `limit` files. One candidate per child: the file its agent
    /// names, else the newest.
    pub fn pass(&mut self, hosted: &Hosted, now: u64, limit: usize) -> Pass {
        if let Err(e) = hosted.claimed_files() {
            crate::lifecycle::log_line(
                &self.home,
                &format!("session migration skipped: claimed sessions: {e}"),
            );
            return Pass::default();
        }
        let archive = archive_dir(&self.home);
        let mut scanned = self.scan();
        scanned.sort_by_key(|p| std::cmp::Reverse(modified_ms(p)));
        let mut by_child: BTreeMap<String, PathBuf> = BTreeMap::new();
        let mut pass = Pass::default();
        for (id, file) in hosted.named_session_files() {
            if child_id_of(&file) == Some(id.as_str())
                && file.parent().is_some_and(|d| !same_dir(d, &archive))
                && file.is_file()
            {
                by_child.insert(id, file);
            }
        }
        for file in scanned {
            let id = child_id_of(&file).unwrap_or_default().to_string();
            match by_child.get(&id) {
                None => {
                    by_child.insert(id, file);
                }
                Some(chosen) if *chosen != file => pass.skipped.push(id),
                Some(_) => {}
            }
        }
        let archived: HashSet<String> = fs::read_dir(&archive)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| child_id_of(&e.path()).map(str::to_string))
            .collect();

        let mut again = false;
        for (id, file) in by_child {
            if pass.moved.len() >= limit {
                again = true;
                break;
            }
            let outcome = if archived.contains(&id) {
                Outcome::Skipped { retry: false }
            } else {
                hosted.archive_session_file(&id, &file, &archive, now)
            };
            match outcome {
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
}

fn same_dir(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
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
    /// Under the hosted lock: `spawn` marks an agent starting under it before
    /// it looks for the session.
    fn archive_session_file(&self, id: &str, file: &Path, archive: &Path, now: u64) -> Outcome {
        let mut g = self.inner.lock().unwrap();
        let old = file.to_string_lossy().into_owned();
        let owns = |a: &super::Agent| a.child_id == id || a.session_file.as_deref() == Some(&old);
        if g.agents.values().any(|a| owns(a) && a.protected_from_gc()) {
            return Outcome::Skipped { retry: true };
        }
        // By name: the reported path may spell the directory differently.
        let open = g
            .open_files
            .values()
            .any(|f| f.file_name() == file.file_name());
        if open {
            return Outcome::Skipped { retry: true };
        }
        if g.claims.holds(file) || g.agents.values().any(|a| owns(a) && a.claimed) {
            return Outcome::Skipped { retry: false };
        }
        // The agent has moved on to another file: this one is not current.
        let current = g.agents.get(id).and_then(|a| a.session_file.as_deref());
        if current.is_some_and(|c| c != old && Path::new(c).exists()) {
            return Outcome::Skipped { retry: false };
        }
        let Some(modified) = modified_ms(file) else {
            return Outcome::Gone;
        };
        if now.saturating_sub(modified) < QUIET_MS {
            return Outcome::Skipped { retry: true };
        }
        let Some(target) = file.file_name().map(|n| archive.join(n)) else {
            return Outcome::Gone;
        };
        if target.symlink_metadata().is_ok()
            || fs::create_dir_all(archive).is_err()
            || fs::rename(file, &target).is_err()
        {
            return Outcome::Skipped { retry: false };
        }
        let new = target.to_string_lossy().into_owned();
        let home = g.home.clone();
        let owners: Vec<String> = g
            .agents
            .values()
            .filter(|a| a.session_file.as_deref() == Some(&old))
            .map(|a| a.child_id.clone())
            .collect();
        for owner in owners {
            if let Some(agent) = g.agents.get_mut(&owner) {
                agent.session_file = Some(new.clone());
                agent.persist(&home);
            }
            g.by_file.remove(&old);
            g.by_file.insert(new.clone(), owner);
        }
        Outcome::Moved
    }
}

#[cfg(test)]
mod tests {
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

    #[test]
    fn argv_opens_an_archived_session_by_path() {
        let home = temp("argv");
        let archive = archive_dir(&home);
        fs::create_dir_all(&archive).unwrap();
        let moved = archive.join("2026-01-01_ch_0000000a.jsonl");
        fs::write(&moved, "{}").unwrap();
        let moved = moved.to_str().unwrap();
        let dir = archive.to_str().unwrap();
        let gone = home.join("old/2026-01-01_ch_0000000a.jsonl");
        let gone = gone.to_str().unwrap();
        let run = |parts: &[&str]| normalize_argv(argv(parts), "/w", &archive);

        // `--session-dir` alone would filter by the directory in the file
        // header, so the file is named outright.
        let by_path = argv(&["pi", "--mode", "rpc", "--session", moved, "--name", "n"]);
        for incoming in [
            vec![
                "pi",
                "--mode",
                "rpc",
                "--session-id",
                "ch_0000000a",
                "--name",
                "n",
            ],
            vec![
                "pi",
                "--mode",
                "rpc",
                "--session-dir",
                dir,
                "--session-id",
                "ch_0000000a",
                "--name",
                "n",
            ],
            vec![
                "pi",
                "--mode",
                "rpc",
                "--session-id",
                "ch_0000000a",
                "--name",
                "n",
                "--session-dir",
                "/elsewhere",
            ],
            vec!["pi", "--mode", "rpc", "--session", gone, "--name", "n"],
        ] {
            assert_eq!(run(&incoming), by_path, "{incoming:?}");
        }
        // Nothing archived for the child: as sent.
        for parts in [
            vec!["pi", "--session-dir", dir, "--session-id", "ch_0000000b"],
            vec!["pi", "--session", "/nowhere/2026_ch_0000000b.jsonl"],
        ] {
            assert_eq!(run(&parts), argv(&parts));
        }
        // A path that still exists is left alone.
        fs::create_dir_all(home.join("old")).unwrap();
        fs::write(gone, "{}").unwrap();
        assert_eq!(
            run(&["pi", "--session", gone]),
            argv(&["pi", "--session", gone])
        );
        let _ = fs::remove_dir_all(&home);
    }
}
