//! Who has a child's session file: what each connection says it has open, what
//! a user's pi has claimed, and which parked child is in a user's pi.

use super::claims::{self, canonical};
use super::{session_migration, Hosted, Inner};
use crate::proto::{ProtoError, E_FORBIDDEN};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// What one connection said, in its Hello, it has open.
pub(super) struct OpenFile {
    pub(super) file: PathBuf,
    /// Said by a hosted child, which claims nothing.
    by_child: bool,
}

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

/// Where the conversations of hosted children are kept.
pub(super) fn archive_dir(home: &Path) -> PathBuf {
    home.join("agents").join("sessions")
}

/// Whether `file` is in the archive, however either is spelled.
pub(super) fn in_archive(home: &Path, file: &Path) -> bool {
    file.parent()
        .is_some_and(|dir| canonical(dir) == canonical(&archive_dir(home)))
}

/// A file in the archive, or with a child's name wherever it is. No record is
/// needed: a pi may open it before the daemon has heard of it.
fn is_child_session(home: &Path, file: &Path) -> bool {
    child_id_of(file).is_some() || in_archive(home, file)
}

/// The child whose record names `file`, however either spells it.
pub(super) fn child_by_file(g: &Inner, file: &str) -> Option<String> {
    if let Some(id) = g.by_file.get(file) {
        return Some(id.clone());
    }
    let real = canonical(Path::new(file));
    g.by_file
        .iter()
        .find(|(f, _)| canonical(Path::new(f)) == real)
        .map(|(_, id)| id.clone())
}

/// What users' pis have open now, by where it leads.
fn open_by_users(g: &Inner) -> HashSet<PathBuf> {
    g.open_files
        .values()
        .filter(|o| !o.by_child)
        .map(|o| canonical(&o.file))
        .collect()
}

/// The refusal of a start while a user's pi has open a file it could write:
/// any of `names`, where it is or under the same name in the archive, or an
/// archived file of the child, which pi opens by the child's id. Whether or not
/// the file is there yet: one file has one writer.
pub(super) fn refuse_if_open(
    g: &Inner,
    child_id: &str,
    cwd: &str,
    names: &[Option<&str>],
) -> Result<(), ProtoError> {
    let archive = archive_dir(&g.home);
    let open = open_by_users(g);
    let named = names.iter().flatten().flat_map(|name| {
        let own = Path::new(cwd).join(name);
        let moved = own.file_name().map(|base| archive.join(base));
        [Some(own), moved].into_iter().flatten()
    });
    let mine = open
        .iter()
        .find(|file| child_id_of(file) == Some(child_id) && in_archive(&g.home, file))
        .cloned();
    match named
        .map(|file| canonical(&file))
        .find(|file| open.contains(file))
        .or(mine)
    {
        Some(file) => Err(ProtoError::new(
            E_FORBIDDEN,
            format!(
                "{} is open in a user's pi; ask the user or wait",
                file.display()
            ),
        )),
        None => Ok(()),
    }
}

pub(super) fn sync_claims(g: &mut Inner, prune: bool) -> Result<(), String> {
    let open = open_by_users(g);
    g.claims.sync(&open, prune)
}

/// What is in use, by where each path leads.
pub(super) struct InUse {
    /// What connections have open, a hosted child's own included.
    pub(super) open: HashSet<PathBuf>,
    /// What records name, with the children naming it.
    pub(super) referenced: HashMap<PathBuf, Vec<String>>,
}

/// Asked before anything is moved or deleted, under the same hold. `Err`: a
/// path cannot be resolved, or the claims cannot be read or written, so no
/// session file may be moved or deleted.
pub(super) fn in_use(g: &mut Inner) -> Result<InUse, String> {
    sync_claims(g, true)?;
    let real = |file: &Path| {
        claims::resolve(file).ok_or_else(|| format!("cannot tell what {} leads to", file.display()))
    };
    let mut used = InUse {
        open: HashSet::new(),
        referenced: HashMap::new(),
    };
    for o in g.open_files.values() {
        used.open.insert(real(&o.file)?);
    }
    for agent in g.agents.values() {
        let named = agent.session_file.iter().chain(&agent.pinned);
        for file in named.chain(&agent.awaited) {
            let file = real(&Path::new(&agent.cwd).join(file))?;
            used.referenced
                .entry(file)
                .or_default()
                .push(agent.child_id.clone());
        }
    }
    Ok(used)
}

/// Where pi's own arguments are: from its first `--mode`, which the extension
/// puts directly after the pi command (what comes before may be a wrapper's),
/// to a `--`.
fn pi_args(argv: &[String]) -> std::ops::Range<usize> {
    let start = argv
        .iter()
        .position(|a| a == "--mode" || a.starts_with("--mode="))
        .unwrap_or(0);
    let end = argv[start..]
        .iter()
        .position(|a| a == "--")
        .map_or(argv.len(), |at| start + at);
    start..end
}

/// Where `name` is among pi's arguments, as `name value` or `name=value`.
fn flag_at(argv: &[String], name: &str) -> Option<usize> {
    pi_args(argv).find(|&at| {
        argv[at]
            .strip_prefix(name)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('='))
    })
}

/// The file `argv` tells pi to open with `--session`.
pub(super) fn session_flag(argv: &[String]) -> Option<&str> {
    let at = flag_at(argv, "--session")?;
    match argv[at].split_once('=') {
        Some((_, value)) => Some(value),
        None => argv.get(at + 1).map(String::as_str),
    }
}

/// `argv` with pi looking for and writing the conversation in `archive`: a
/// `--session-dir` before its `--session-id`. As sent without a
/// `--session-id`, or when it says itself where the conversation is.
pub(super) fn with_session_dir(mut argv: Vec<String>, archive: &Path) -> Vec<String> {
    let placed = ["--session", "--session-dir"]
        .iter()
        .any(|name| flag_at(&argv, name).is_some());
    if let Some(at) = flag_at(&argv, "--session-id").filter(|_| !placed) {
        let dir = archive.to_string_lossy().into_owned();
        argv.splice(at..at, ["--session-dir".to_string(), dir]);
    }
    argv
}

/// `argv` with pi's own flags for where the conversation is replaced by
/// `flags`.
pub(super) fn with_session_flags(argv: &[String], flags: &[&str]) -> Vec<String> {
    let mut argv = argv.to_vec();
    let mut first = None;
    for name in ["--session", "--session-dir", "--session-id"] {
        while let Some(at) = flag_at(&argv, name) {
            let end = match argv[at].contains('=') {
                true => at + 1,
                false => (at + 2).min(argv.len()),
            };
            argv.drain(at..end);
            first = Some(first.map_or(at, |f: usize| f.min(at)));
        }
    }
    let at = first
        .unwrap_or_else(|| pi_args(&argv).end)
        .min(pi_args(&argv).end);
    argv.splice(at..at, flags.iter().map(|f| f.to_string()));
    argv
}

/// Whether the pi started for `child_id` belongs in the archive: its
/// conversation is there, or it has none anywhere. `recorded` is what the
/// control record names; `known`, that there is a record.
// deferred: a caller that states no `conversation`, for a child whose record is gone and whose file was never moved nor claimed (a link, a duplicate), once the migration has finished and forgotten its directory | impact: it is started on a new, empty conversation | trigger: reports from such callers; one that states `required` is refused instead
pub(super) fn keeps_in_archive(
    home: &Path,
    claimed: &BTreeSet<PathBuf>,
    child_id: &str,
    cwd: &str,
    recorded: Option<&str>,
    known: bool,
) -> bool {
    if let Some(file) = recorded {
        let file = Path::new(cwd).join(file);
        if in_archive(home, &file) {
            return true;
        }
        // One that cannot be looked at may well be there.
        if file.try_exists().unwrap_or(true) {
            return false;
        }
    }
    let archived = std::fs::read_dir(archive_dir(home)).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|e| child_id_of(&e.path()) == Some(child_id))
    });
    archived
        || (!known
            && !claimed.iter().any(|f| child_id_of(f) == Some(child_id))
            && !session_migration::may_hold(home, child_id))
}

/// Give a parked child to the pi that opened its file: its parent cannot drive
/// it until that pi, and any that opened it since, are gone.
fn take_over(g: &mut Inner, id: &str, conn_id: u64, session_id: &str) {
    let home = g.home.clone();
    let Some(agent) = g.agents.get_mut(id) else {
        return;
    };
    if agent.claimed_from.is_none() {
        agent.claimed_from = Some(agent.parent_session.clone());
    }
    agent.parent_session = session_id.to_string();
    agent.driver = "external".into();
    agent.claimers.retain(|(conn, _)| *conn != conn_id);
    agent.claimers.push((conn_id, session_id.to_string()));
    agent.persist(&home);
}

/// Forget what `conn_id` had open, and give a child it held to the latest
/// remaining opener, or back to its parent. Returns the children that changed.
pub(super) fn release(g: &mut Inner, conn_id: u64) -> Vec<String> {
    g.open_files.remove(&conn_id);
    let home = g.home.clone();
    let mut changed = Vec::new();
    for agent in g.agents.values_mut() {
        let openers = agent.claimers.len();
        agent.claimers.retain(|(conn, _)| *conn != conn_id);
        if agent.claimers.len() == openers {
            continue;
        }
        if let Some((_, session)) = agent.claimers.last() {
            if agent.parent_session == *session {
                continue;
            }
            agent.parent_session = session.clone();
        } else {
            if let Some(parent) = agent.claimed_from.take() {
                agent.parent_session = parent;
            }
            if agent.driver == "external" {
                agent.driver = "parent".into();
                // Its retention counts from when the user let go.
                agent.idle_since = Some(crate::proto::now_ms());
            }
        }
        agent.persist(&home);
        changed.push(agent.child_id.clone());
    }
    changed
}

impl Hosted {
    /// The session file a Hello named: open on that connection and, unless a
    /// hosted child said so, claimed if it is a child's, taking the child if
    /// it is parked. Returns the child taken.
    pub fn open_session(
        &self,
        conn_id: u64,
        session_id: &str,
        file: &str,
        by_child: bool,
    ) -> Option<String> {
        let mut g = self.inner.lock().unwrap();
        let path = PathBuf::from(file);
        g.open_files.insert(
            conn_id,
            OpenFile {
                file: path.clone(),
                by_child,
            },
        );
        if by_child {
            return None;
        }
        let taken = child_by_file(&g, file)
            .filter(|id| g.agents.get(id).is_some_and(|a| a.residency == "parked"));
        if let Some(id) = &taken {
            take_over(&mut g, id, conn_id, session_id);
        }
        // Under either name: a link to a child's file is that file.
        let real = canonical(&path);
        if taken.is_some() || is_child_session(&g.home, &path) || is_child_session(&g.home, &real) {
            g.claims.add(&real);
            if let Err(e) = sync_claims(&mut g, false) {
                crate::lifecycle::log_line(&g.home, &format!("claimed sessions not saved: {e}"));
            }
        }
        taken
    }

    /// Delete those of `batch`, expired files the scan found in the archive,
    /// that nothing keeps. Returns their names. `Err`: nothing may be deleted.
    pub fn remove_archived(
        &self,
        batch: &[PathBuf],
        retention_ms: u64,
    ) -> Result<Vec<String>, String> {
        let mut g = self.inner.lock().unwrap();
        if crate::gc::is_link(&archive_dir(&g.home)) {
            return Ok(Vec::new());
        }
        let used = in_use(&mut g)?;
        let removed = batch.iter().filter(|file| {
            let Some(real) = claims::resolve(file) else {
                return false;
            };
            let kept = g.claims.holds(&real)
                || used.open.contains(&real)
                || used.referenced.contains_key(&real)
                || child_id_of(file).is_some_and(|id| g.agents.contains_key(id));
            // Asked again: written since, or no longer a file.
            !kept
                && crate::gc::archive_expired(file, retention_ms)
                && std::fs::remove_file(file).is_ok()
        });
        Ok(removed
            .filter_map(|file| file.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .collect())
    }

    /// Drop the claims of files that are gone and open in no user's pi. Only
    /// once the pis of before a start have had time to say what they have open.
    pub fn prune_claims(&self) {
        let mut g = self.inner.lock().unwrap();
        // A set that cannot be saved is reported by whoever would remove.
        let _ = sync_claims(&mut g, true);
    }
}

#[cfg(test)]
pub(super) mod fixtures {
    use super::*;
    use std::fs;
    use std::time::{Duration, SystemTime};

    pub const HOUR: u64 = 3_600_000;

    /// A home with control records whose sessions sit in pi's default per-cwd
    /// directories, removed when dropped.
    pub struct Home {
        pub home: PathBuf,
        /// `<pi agent dir>/sessions`, inside the home.
        pub root: PathBuf,
    }

    impl Home {
        pub fn new(tag: &str) -> Home {
            let home = std::env::temp_dir().join(format!(
                "pi-famulus-files-{tag}-{}-{}",
                std::process::id(),
                crate::proto::now_ms()
            ));
            fs::create_dir_all(home.join("agents")).unwrap();
            // As it is spelled once resolved, which is how claims are kept.
            let home = home.canonicalize().unwrap();
            let root = home.join("pi/sessions");
            fs::create_dir_all(root.join("--w-a--")).unwrap();
            fs::create_dir_all(root.join("--w-b--")).unwrap();
            Home { home, root }
        }

        /// A session file last written two hours ago.
        pub fn file(&self, dir: &str, name: &str) -> PathBuf {
            let path = self.root.join(dir).join(name);
            fs::write(&path, format!("conversation {name}")).unwrap();
            touch(&path, 2 * HOUR);
            path
        }

        pub fn child(&self, id: &str) -> PathBuf {
            let file = self.file("--w-a--", &format!("2026-01-01_{id}.jsonl"));
            self.record(id, &file);
            file
        }

        pub fn record(&self, id: &str, session_file: &Path) {
            let record = serde_json::json!({
                "child_id": id, "parent_session": "s1", "run_id": "r1", "name": "n",
                "token": "t", "argv": ["pi"], "cwd": "/", "env": {},
                "residency": "parked", "activity": "idle", "driver": "parent",
                "session_file": session_file, "pi_session_id": id,
                "cache_expires_at": null, "last_text": "",
            });
            let path = self.home.join(format!("agents/{id}.json"));
            fs::write(path, record.to_string()).unwrap();
        }

        pub fn on_record(&self, id: &str, field: &str) -> String {
            let path = self.home.join(format!("agents/{id}.json"));
            let v: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            v[field].as_str().unwrap().to_string()
        }

        pub fn recorded(&self, id: &str) -> String {
            self.on_record(id, "session_file")
        }

        pub fn load(&self) -> Hosted {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            Hosted::new(self.home.clone(), tx)
        }

        /// The paths in `claimed-sessions.json`.
        pub fn claims(&self) -> Vec<PathBuf> {
            fs::read(self.home.join("claimed-sessions.json"))
                .map_or_else(|_| Vec::new(), |b| serde_json::from_slice(&b).unwrap())
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.home);
        }
    }

    pub fn touch(path: &Path, age_ms: u64) {
        let at = SystemTime::now() - Duration::from_millis(age_ms);
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(at).unwrap();
    }

    pub fn text(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;
    use std::fs;

    const CHILD: &str = "ch_0000000a";

    fn agent(hosted: &Hosted, id: &str) -> (String, String) {
        let g = hosted.inner.lock().unwrap();
        let a = &g.agents[id];
        (a.parent_session.clone(), a.driver.clone())
    }

    fn owned_by(parent: &str) -> (String, String) {
        (parent.into(), "parent".into())
    }

    fn held_by(session: &str) -> (String, String) {
        (session.into(), "external".into())
    }

    fn may_drive(hosted: &Hosted, session: &str) -> bool {
        hosted
            .authorize("parent", Some(session), None, CHILD, false)
            .is_ok()
    }

    #[test]
    fn a_child_is_its_latest_connected_openers_and_then_its_parents_again() {
        let fx = Home::new("takeover");
        let file = text(&fx.child(CHILD));
        let hosted = fx.load();

        assert_eq!(
            hosted.open_session(7, "first", &file, false).as_deref(),
            Some(CHILD)
        );
        hosted.open_session(8, "second", &file, false);
        assert_eq!(agent(&hosted, CHILD), held_by("second"));
        assert!(!may_drive(&hosted, "s1"), "the parent is kept out");
        assert_eq!(
            fx.on_record(CHILD, "parent_session"),
            "s1",
            "what a restart reads"
        );
        hosted.park(CHILD, "interrupt").unwrap();
        assert_eq!(agent(&hosted, CHILD), held_by("second"));

        hosted.drop_conn(8);
        assert_eq!(agent(&hosted, CHILD), held_by("first"));
        hosted.drop_conn(7);
        assert_eq!(agent(&hosted, CHILD), owned_by("s1"));
        assert!(may_drive(&hosted, "s1"));
        assert_eq!(fx.on_record(CHILD, "driver"), "parent");
    }

    #[test]
    fn a_restart_gives_a_taken_child_back_to_its_parent_and_keeps_the_claim() {
        let fx = Home::new("takeover-restart");
        let file = fx.child(CHILD);
        let hosted = fx.load();
        hosted.open_session(7, "user", &text(&file), false);
        drop(hosted);

        let hosted = fx.load();

        assert_eq!(agent(&hosted, CHILD), owned_by("s1"));
        assert_eq!(fx.claims(), [file]);
    }

    #[test]
    fn a_users_pi_claims_a_childs_file_by_name_or_by_place() {
        let fx = Home::new("claim-forms");
        // No record of either.
        let named = fx.file("--w-a--", "2026-01-01_ch_0000000e.jsonl");
        let archive = archive_dir(&fx.home);
        fs::create_dir_all(&archive).unwrap();
        let archived = archive.join("other.jsonl");
        fs::write(&archived, "x").unwrap();
        let own = fx.file("--w-a--", "2026-01-01_0199aaaa.jsonl");
        let childs = fx.file("--w-a--", "2026-01-01_ch_0000000f.jsonl");
        let hosted = fx.load();

        hosted.open_session(1, "u", &text(&named), false);
        hosted.open_session(2, "u", &text(&archived), false);
        hosted.open_session(3, "u", &text(&own), false);
        hosted.open_session(4, "u", &text(&childs), true);

        let mut expected = vec![archived, named];
        expected.sort();
        assert_eq!(fx.claims(), expected);
    }

    #[test]
    fn a_claim_goes_only_with_a_file_that_is_gone_and_open_nowhere() {
        let fx = Home::new("claim-drop");
        let kept = fx.file("--w-a--", "2026-01-01_ch_0000000a.jsonl");
        let gone = fx.file("--w-a--", "2026-01-01_ch_0000000b.jsonl");
        // pi names its file before it writes it.
        let unwritten = fx.root.join("--w-a--/2026-01-01_ch_0000000c.jsonl");
        let hosted = fx.load();
        for (conn, file) in [&kept, &gone, &unwritten].into_iter().enumerate() {
            hosted.open_session(conn as u64, "u", &text(file), false);
        }
        fs::remove_file(&gone).unwrap();
        hosted.prune_claims();
        assert_eq!(fx.claims().len(), 3, "open, so none goes");
        hosted.drop_conn(1);
        hosted.drop_conn(2);

        // A restart alone drops nothing.
        let hosted = fx.load();
        hosted.open_session(9, "u", &text(&unwritten), false);
        assert_eq!(fx.claims().len(), 3);
        hosted.prune_claims();
        assert_eq!(fx.claims(), [kept, unwritten]);
    }

    #[test]
    fn a_record_left_claimed_by_an_earlier_version_is_a_claim() {
        let fx = Home::new("claim-old");
        let file = fx.child(CHILD);
        let path = fx.home.join(format!("agents/{CHILD}.json"));
        let record = fs::read_to_string(&path)
            .unwrap()
            .replace(r#""driver":"parent""#, r#""driver":"external""#);
        fs::write(&path, record).unwrap();

        fx.load();

        assert_eq!(fx.claims(), [file]);
    }

    /// The claim made by opening `through` is of the file it leads to.
    #[cfg(unix)]
    fn claimed_through(fx: &Home, through: &Path, target: &Path) {
        let hosted = fx.load();
        hosted.open_session(1, "u", &text(through), false);
        assert_eq!(fx.claims(), [target.to_path_buf()]);
        assert!(hosted.inner.lock().unwrap().claims.holds(through));
    }

    #[cfg(unix)]
    fn link(to: &Path, at: &Path) {
        std::os::unix::fs::symlink(to, at).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_claim_through_a_link_is_of_its_file() {
        let fx = Home::new("link");
        let target = fx.file("--w-a--", "2026-01-01_ch_0000000a.jsonl");
        let alias = fx.home.join("favorite.jsonl");
        link(&target, &alias);
        claimed_through(&fx, &alias, &target);
    }

    #[cfg(unix)]
    #[test]
    fn a_claim_through_a_link_to_a_file_not_yet_there_is_of_that_file() {
        let fx = Home::new("dangling");
        let target = fx.root.join("--w-a--/2026-01-01_ch_0000000a.jsonl");
        let alias = fx.home.join("favorite.jsonl");
        link(&target, &alias);
        claimed_through(&fx, &alias, &target);
    }

    #[cfg(unix)]
    #[test]
    fn a_claim_through_two_links_and_a_relative_one_is_of_its_file() {
        let fx = Home::new("chain");
        let target = fx.file("--w-a--", "2026-01-01_ch_0000000a.jsonl");
        let first = fx.home.join("first.jsonl");
        link(Path::new("second.jsonl"), &first);
        link(
            Path::new("pi/sessions/--w-a--/2026-01-01_ch_0000000a.jsonl"),
            &fx.home.join("second.jsonl"),
        );
        claimed_through(&fx, &first, &target);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_that_leads_nowhere_in_particular_cannot_be_resolved() {
        let fx = Home::new("loop");
        let (a, b) = (fx.home.join("a.jsonl"), fx.home.join("b.jsonl"));
        link(&b, &a);
        link(&a, &b);
        assert_eq!(claims::resolve(&a), None);
        // No more than 40 are followed (fewer where the system gives up
        // sooner), and what is past that cannot be told.
        let mut last = fx.home.join("end.jsonl");
        for i in 0..50 {
            let next = fx.home.join(format!("l{i}"));
            link(&last, &next);
            last = next;
        }
        assert_eq!(claims::resolve(&last), None);
    }
}

#[cfg(test)]
mod start_tests {
    use super::fixtures::*;
    use super::*;
    use std::fs;

    const A: &str = "ch_0000000a";

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_session_dir_goes_before_pis_session_id_and_nowhere_else() {
        let archive = Path::new("/a");
        let placed = |parts: &[&str]| with_session_dir(argv(parts), archive);
        assert_eq!(
            placed(&["pi", "--mode", "rpc", "--session-id", "x", "-a"]),
            argv(&[
                "pi",
                "--mode",
                "rpc",
                "--session-dir",
                "/a",
                "--session-id",
                "x",
                "-a"
            ])
        );
        let wrapped = [
            "w",
            "--session-dir",
            "d",
            "--",
            "pi",
            "--mode=rpc",
            "--session-id=x",
        ];
        let mut expected = argv(&wrapped);
        expected.splice(6..6, argv(&["--session-dir", "/a"]));
        assert_eq!(placed(&wrapped), expected, "a wrapper's flags are not pi's");
        for as_sent in [
            &["pi", "--mode", "rpc"][..],
            &["pi", "--session-dir=/d", "--session-id", "x"],
            &["pi", "--session", "f", "--session-id", "x"],
            &["pi", "--", "--session-id", "x"],
        ] {
            assert_eq!(placed(as_sent), argv(as_sent), "{as_sent:?}");
        }
    }

    #[test]
    fn the_record_then_the_files_decide_where_a_start_looks() {
        let fx = Home::new("start-dir");
        let archive = archive_dir(&fx.home);
        fs::create_dir_all(&archive).unwrap();
        let none = BTreeSet::new();
        let keeps = |claimed: &BTreeSet<PathBuf>, recorded: Option<&Path>, known| {
            let recorded = recorded.map(text);
            keeps_in_archive(&fx.home, claimed, A, "/", recorded.as_deref(), known)
        };
        // A first launch: no record, no file.
        assert!(keeps(&none, None, false));
        // A record that names none, and no file in the archive: as sent.
        assert!(!keeps(&none, None, true));

        let old = fx.file("--w-a--", &format!("2026-01-01_{A}.jsonl"));
        let new = archive.join(format!("2026-01-01_{A}.jsonl"));
        // No record, a claimed file or one still to be migrated.
        assert!(!keeps(&BTreeSet::from([old.clone()]), None, false));
        super::super::session_migration::note_directories(&fx.home, [old.clone()].into_iter());
        assert!(!keeps(&none, None, false));

        // The record comes first, whatever else there is.
        fs::write(&new, "x").unwrap();
        assert!(!keeps(&none, Some(&old), true), "still in the old place");
        assert!(keeps(&none, Some(&new), true));
        fs::remove_file(&old).unwrap();
        assert!(
            keeps(&none, Some(&old), true),
            "gone, and the archive has it"
        );
        assert!(keeps(&none, None, false));
    }
}

#[cfg(all(test, unix))]
mod cleanup_tests {
    use super::fixtures::*;
    use super::*;
    use std::fs;

    const A: &str = "ch_0000000a";
    const B: &str = "ch_0000000b";
    const KEEP: u64 = crate::gc::DEFAULT_SUBAGENT_SESSION_RETENTION_MS;

    /// A home with one expired conversation of `A` in the archive, no record
    /// of anyone, and another nothing keeps.
    fn expired(tag: &str) -> (Home, PathBuf, PathBuf) {
        let fx = Home::new(tag);
        fs::create_dir_all(archive_dir(&fx.home)).unwrap();
        let old = |name: &str| {
            let file = archive_dir(&fx.home).join(name);
            fs::write(&file, "x").unwrap();
            touch(&file, KEEP + HOUR);
            file
        };
        let file = old(&format!("2026-01-01_{A}.jsonl"));
        let other = old("2026-01-01_ch_0000000f.jsonl");
        (fx, file, other)
    }

    fn sweep(fx: &Home, hosted: &Hosted) -> Result<Vec<String>, String> {
        hosted.remove_archived(&crate::gc::scan_archive(&fx.home, KEEP), KEEP)
    }

    /// What `arrange` says keeps the first file, and only it.
    fn kept_when(tag: &str, arrange: impl FnOnce(&Home, &Hosted, &Path)) {
        let (fx, file, other) = expired(tag);
        let hosted = fx.load();
        arrange(&fx, &hosted, &file);
        sweep(&fx, &hosted).unwrap();
        assert!(file.exists(), "kept");
        assert!(!other.exists(), "the one nothing keeps goes");
    }

    /// A parked child of another name, to hang a reference on.
    fn other_child(hosted: &Hosted, change: impl FnOnce(&mut super::super::Agent)) {
        hosted.insert_warm_for_test(B, "p");
        let mut g = hosted.inner.lock().unwrap();
        let agent = g.agents.get_mut(B).unwrap();
        agent.residency = "parked".into();
        change(agent);
    }

    #[test]
    fn an_expired_conversation_that_nothing_keeps_goes() {
        let (fx, file, other) = expired("clean");
        let young = archive_dir(&fx.home).join("young.jsonl");
        fs::write(&young, "x").unwrap();
        touch(&young, KEEP - HOUR);
        let deeper = archive_dir(&fx.home).join("sub/2026-01-01_ch_0000000e.jsonl");
        fs::create_dir_all(deeper.parent().unwrap()).unwrap();
        fs::write(&deeper, "x").unwrap();
        touch(&deeper, KEEP + HOUR);
        let note = archive_dir(&fx.home).join("note.txt");
        fs::write(&note, "x").unwrap();
        touch(&note, KEEP + HOUR);

        assert_eq!(sweep(&fx, &fx.load()).unwrap().len(), 2);

        assert!(!file.exists() && !other.exists());
        assert!(young.exists() && deeper.exists() && note.exists());
    }

    #[test]
    fn a_claimed_conversation_stays() {
        kept_when("clean-claimed", |_, hosted, file| {
            hosted.open_session(1, "u", &text(file), false);
            hosted.drop_conn(1);
        });
    }

    #[test]
    fn a_conversation_a_connection_has_open_stays() {
        kept_when("clean-open", |_, hosted, file| {
            hosted.open_session(1, "u", &text(file), true);
        });
    }

    #[test]
    fn a_conversation_a_record_names_stays() {
        kept_when("clean-named", |fx, hosted, file| {
            let alias = fx.home.join("alias.jsonl");
            std::os::unix::fs::symlink(file, &alias).unwrap();
            other_child(hosted, |a| a.session_file = Some(text(&alias)));
        });
    }

    #[test]
    fn a_conversation_a_child_is_being_started_on_stays() {
        kept_when("clean-pinned", |_, hosted, file| {
            other_child(hosted, |a| a.pinned = Some(text(file)));
        });
    }

    #[test]
    fn a_conversation_of_a_child_still_in_memory_stays() {
        kept_when("clean-known", |_, hosted, _| {
            hosted.insert_warm_for_test(A, "p");
        });
    }

    #[test]
    fn a_conversation_written_since_the_scan_stays() {
        let (fx, file, other) = expired("clean-written");
        let hosted = fx.load();
        let found = crate::gc::scan_archive(&fx.home, KEEP);
        fs::write(&file, "more").unwrap();
        hosted.remove_archived(&found, KEEP).unwrap();
        assert!(file.exists() && !other.exists());
    }

    #[test]
    fn a_file_just_written_stays_whatever_the_retention() {
        let fx = Home::new("clean-fresh");
        fs::create_dir_all(archive_dir(&fx.home)).unwrap();
        fs::write(archive_dir(&fx.home).join("new.jsonl"), "x").unwrap();
        assert!(crate::gc::scan_archive(&fx.home, 0).is_empty());
    }

    #[test]
    fn what_is_no_longer_a_file_of_the_archive_stays() {
        let (fx, file, other) = expired("clean-replaced");
        let hosted = fx.load();
        let found = crate::gc::scan_archive(&fx.home, KEEP);
        let outside = fx.home.join("outside.jsonl");
        fs::rename(&file, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &file).unwrap();
        hosted.remove_archived(&found, 0).unwrap();
        assert!(fs::symlink_metadata(&file).unwrap().is_symlink());
        assert!(outside.exists() && !other.exists());
        assert!(
            crate::gc::scan_archive(&fx.home, 0).is_empty(),
            "no link is taken"
        );
    }

    #[test]
    fn an_unreadable_claims_file_stops_the_round() {
        let (fx, file, other) = expired("clean-claims");
        let hosted = fx.load();
        fs::write(fx.home.join("claimed-sessions.json"), "{").unwrap();
        assert!(sweep(&fx, &hosted).is_err());
        assert!(file.exists() && other.exists());
    }

    #[test]
    fn an_open_path_that_cannot_be_resolved_stops_the_round() {
        let (fx, file, other) = expired("clean-loop");
        let hosted = fx.load();
        let (a, b) = (fx.home.join("a.jsonl"), fx.home.join("b.jsonl"));
        std::os::unix::fs::symlink(&b, &a).unwrap();
        std::os::unix::fs::symlink(&a, &b).unwrap();
        hosted.open_session(1, "u", &text(&a), true);
        assert!(sweep(&fx, &hosted).is_err());
        assert!(file.exists() && other.exists());
        hosted.drop_conn(1);
        assert_eq!(sweep(&fx, &hosted).unwrap().len(), 2);
    }

    #[test]
    fn nothing_is_removed_from_an_archive_that_is_a_link() {
        let (fx, file, other) = expired("clean-linked");
        let hosted = fx.load();
        let found = crate::gc::scan_archive(&fx.home, KEEP);
        let elsewhere = fx.home.join("elsewhere");
        fs::rename(archive_dir(&fx.home), &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, archive_dir(&fx.home)).unwrap();

        // Linked between the scan and the removal, and at the scan.
        assert!(hosted.remove_archived(&found, KEEP).unwrap().is_empty());
        assert!(crate::gc::scan_archive(&fx.home, KEEP).is_empty());

        assert!(file.exists() && other.exists());
    }
}
