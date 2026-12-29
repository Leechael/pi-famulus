//! Moving the conversations earlier versions left among pi's own sessions into
//! the archive, a batch per sweep.
//!
//! A move is a `rename` (a copy, across filesystems), never over an existing
//! file and never of a file that may be in use. The record is rewritten under
//! the same hold, and `load()` repairs one a crash left behind. A file that
//! does not move stays where it is.

use super::claims::{canonical, resolve};
use super::session_files::{archive_dir, child_id_of, in_archive, in_use, InUse};
use super::{Agent, Hosted, Inner};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Most files moved per sweep.
pub const MIGRATION_BATCH: usize = 1_000;
/// Most files looked at per hold of the state lock.
const COMMIT_BATCH: usize = 64;
/// A file written more recently than this may still have a pi appending to it.
const QUIET_MS: u64 = 3_600_000;

/// The directories to move files from, kept until there is nothing left to do:
/// the records naming them are reclaimed long before.
fn state_path(home: &Path) -> PathBuf {
    home.join("session-migration.json")
}

/// Whether there may be anything left to move.
pub fn pending(home: &Path) -> bool {
    state_path(home).exists()
}

fn directories(home: &Path) -> Vec<PathBuf> {
    fs::read(state_path(home))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Add the directories of `named`, session files the control records name, to
/// those kept. Call before any record is reclaimed.
pub(super) fn note_directories(home: &Path, named: impl Iterator<Item = PathBuf>) {
    let mut dirs = directories(home);
    let kept = dirs.len();
    for file in named.filter(|f| child_id_of(f).is_some() && !in_archive(home, f)) {
        dirs.extend(file.parent().map(Path::to_path_buf));
    }
    if dirs.len() == kept {
        return;
    }
    dirs.sort();
    dirs.dedup();
    // Atomically: a torn file would forget where to look.
    let path = state_path(home);
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let written = serde_json::to_vec(&dirs)
        .map_err(io::Error::from)
        .and_then(|bytes| fs::write(&tmp, bytes))
        .and_then(|()| fs::rename(&tmp, &path));
    if let Err(e) = written {
        crate::lifecycle::log_line(home, &format!("session migration: state not saved: {e}"));
    }
}

/// Where `session_file` is now, if it left for the archive without the record
/// hearing of it.
pub(super) fn repointed(home: &Path, session_file: &str) -> Option<String> {
    let path = Path::new(session_file);
    let moved = archive_dir(home).join(path.file_name()?);
    // A path that cannot be looked at is not a file that has left.
    let gone = matches!(fs::metadata(path), Err(e) if e.kind() == ErrorKind::NotFound);
    (gone && moved.exists()).then(|| moved.to_string_lossy().into_owned())
}

/// The session file a control record names, however little else of it parses.
pub(super) fn recorded_file(record: &[u8]) -> Option<PathBuf> {
    #[derive(serde::Deserialize)]
    struct Record {
        session_file: Option<PathBuf>,
    }
    serde_json::from_slice::<Record>(record).ok()?.session_file
}

/// A directory with the name pi gives a cwd's sessions.
fn is_per_cwd(dir: &Path) -> bool {
    dir.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.len() >= 4 && n.starts_with("--") && n.ends_with("--"))
}

/// The child session files in the kept directories. A directory with pi's
/// per-cwd name stands for the per-cwd directories of its sessions root. The
/// second value: a directory that is there but could not be read, so the files
/// are not all of them.
fn scan(home: &Path) -> (Vec<PathBuf>, Option<(PathBuf, io::Error)>) {
    let mut unread = None;
    let mut list = |dir: &Path| {
        let entries: io::Result<Vec<fs::DirEntry>> =
            fs::read_dir(dir).and_then(|entries| entries.collect());
        entries.unwrap_or_else(|e| {
            if e.kind() != ErrorKind::NotFound {
                unread = Some((dir.to_path_buf(), e));
            }
            Vec::new()
        })
    };
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut roots = HashSet::new();
    for dir in directories(home) {
        match dir.parent().filter(|_| is_per_cwd(&dir)) {
            Some(root) if roots.insert(root.to_path_buf()) => dirs.extend(
                list(root)
                    .into_iter()
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                    .map(|e| e.path())
                    .filter(|p| is_per_cwd(p)),
            ),
            Some(_) => {}
            None => dirs.push(dir),
        }
    }
    dirs.sort();
    dirs.dedup();
    let archive = canonical(&archive_dir(home));
    dirs.retain(|d| canonical(d) != archive);
    let files = dirs
        .iter()
        .flat_map(|d| list(d))
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path())
        .filter(|p| child_id_of(p).is_some())
        .collect();
    (files, unread)
}

/// Whether a directory still to be migrated from has a file of `child_id`, or
/// cannot be read to tell.
pub(super) fn may_hold(home: &Path, child_id: &str) -> bool {
    let (files, unread) = scan(home);
    unread.is_some() || files.iter().any(|f| child_id_of(f) == Some(child_id))
}

/// Run `f` with the state lock held, given the connected pi sessions; `false`,
/// without running it, when nothing may be moved or deleted now.
pub type Hold<'a> = dyn FnMut(&mut dyn FnMut(&Hosted, &HashSet<String>)) -> bool + 'a;

/// What one pass did, by child id.
#[derive(Debug, Default)]
pub struct Pass {
    pub moved: Vec<String>,
    pub skipped: Vec<String>,
}

enum Outcome {
    Moved,
    /// The filesystem refused: always worth another try.
    Failed(io::Error),
    /// `retry`: what stands in the way will pass.
    Skipped {
        retry: bool,
    },
    Gone,
}

pub type Rename = fn(&Path, &Path) -> io::Result<()>;

/// Move up to `limit` files into the archive. One candidate per child: the
/// file its record names, else the newest.
pub fn pass(home: &Path, limit: usize, rename: Rename, hold: &mut Hold) -> Pass {
    let mut done = Pass::default();
    let archive = archive_dir(home);
    if !pending(home) || crate::gc::is_link(&archive) {
        return done;
    }
    let mut named = Vec::new();
    if !hold(&mut |hosted, _| named = hosted.named_session_files()) {
        return done;
    }
    let (files, unread) = scan(home);
    let mut retry = unread.is_some();
    if let Some((dir, e)) = unread {
        crate::lifecycle::log_line(
            home,
            &format!("session migration: cannot read {}: {e}", dir.display()),
        );
    }

    let mut by_child: BTreeMap<String, PathBuf> = named
        .into_iter()
        .filter(|(id, file)| {
            child_id_of(file) == Some(id.as_str())
                && !in_archive(home, file)
                // Not what a link leads to: the scan takes no link either.
                && fs::symlink_metadata(file).is_ok_and(|m| m.is_file())
        })
        .collect();
    // Newest first, so that no older file of a child overtakes it. One whose
    // age cannot be read sorts first for the same reason.
    let mut scanned: Vec<(u64, PathBuf)> = files
        .into_iter()
        .map(|p| (modified_ms(&p).unwrap_or(u64::MAX), p))
        .collect();
    scanned.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    for (_, file) in scanned {
        let id = child_id_of(&file).unwrap_or_default().to_string();
        match by_child.get(&id) {
            None => {
                by_child.insert(id, file);
            }
            Some(chosen) if canonical(chosen) != canonical(&file) => done.skipped.push(id),
            Some(_) => {}
        }
    }

    let candidates: Vec<(String, PathBuf)> = by_child.into_iter().collect();
    let mut failure = None;
    let mut settle = |done: &mut Pass, id: &str, file: &Path, outcome: Outcome| match outcome {
        Outcome::Moved => done.moved.push(id.to_string()),
        Outcome::Skipped { retry: again } => {
            retry |= again;
            done.skipped.push(id.to_string());
        }
        Outcome::Failed(e) => {
            done.skipped.push(id.to_string());
            failure = Some((file.to_path_buf(), e));
        }
        Outcome::Gone => {}
    };
    let mut rest = candidates.as_slice();
    while !rest.is_empty() && done.moved.len() < limit {
        if rest.len() < candidates.len() {
            crate::gc::pause_between_batches();
        }
        let room = limit - done.moved.len();
        let batch = &rest[..rest.len().min(COMMIT_BATCH).min(room)];
        rest = &rest[batch.len()..];
        let mut outcomes = Vec::new();
        if !hold(&mut |hosted, connected| {
            outcomes = hosted.move_files(batch, connected, rename);
        }) {
            rest = &candidates;
            break;
        }
        for ((id, file), outcome) in batch.iter().zip(outcomes) {
            let outcome = match outcome {
                Outcome::Failed(e) if e.kind() == ErrorKind::CrossesDevices => {
                    copy_across(&archive, id, file, hold)
                }
                other => other,
            };
            settle(&mut done, id, file, outcome);
        }
    }
    let failed = failure.is_some();
    if let Some((file, e)) = failure {
        crate::lifecycle::log_line(
            home,
            &format!(
                "session migration: cannot move {}: {e} (will retry)",
                file.display()
            ),
        );
    }
    if done.moved.is_empty() && !retry && !failed && rest.is_empty() {
        hold(&mut |_, _| {
            let _ = fs::remove_file(state_path(home));
        });
    }
    if !done.moved.is_empty() {
        crate::lifecycle::log_line(
            home,
            &format!(
                "session migration: moved {} child session file(s), skipped {}; moved: {}",
                done.moved.len(),
                done.skipped.len(),
                crate::gc::log_ids(&done.moved),
            ),
        );
    }
    done
}

/// The archive is on another filesystem: copy there off the lock, then put the
/// copy in place if the file is still eligible and unchanged.
fn copy_across(archive: &Path, id: &str, file: &Path, hold: &mut Hold) -> Outcome {
    let Some(name) = file.file_name() else {
        return Outcome::Gone;
    };
    // Not `.jsonl`: neither a session to open nor one to sweep.
    let temp = archive.join(format!(".{}.copy", name.to_string_lossy()));
    let mut outcome = Outcome::Skipped { retry: true };
    // A copy an earlier move left behind. Removing it is a removal like any
    // other, so it takes a hold, and so does removing this one.
    if fs::symlink_metadata(&temp).is_ok()
        && !hold(&mut |_, _| {
            let _ = fs::remove_file(&temp);
        })
    {
        return outcome;
    }
    match copy_aside(file, &temp) {
        Ok(copied) => {
            hold(&mut |hosted, connected| {
                outcome = hosted.place_copy(id, file, &temp, copied, connected);
            });
        }
        Err(e) => outcome = Outcome::Failed(e),
    }
    hold(&mut |_, _| {
        let _ = fs::remove_file(&temp);
    });
    outcome
}

/// The length and mtime of the file a copy was made of.
type Stamp = (u64, SystemTime);

fn stamp_of(file: &Path) -> io::Result<Stamp> {
    let meta = fs::metadata(file)?;
    Ok((meta.len(), meta.modified()?))
}

/// A synced private copy of `file` at `temp`, where there is no file.
fn copy_aside(file: &Path, temp: &Path) -> io::Result<Stamp> {
    let stamp = stamp_of(file)?;
    if let Some(dir) = temp.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut out = options.open(temp)?;
    io::copy(&mut fs::File::open(file)?, &mut out)?;
    out.sync_all()?;
    Ok(stamp)
}

fn set_modified(file: &Path, at: SystemTime) -> io::Result<()> {
    fs::File::options().write(true).open(file)?.set_modified(at)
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

    /// Rename each of `batch` into the archive and repoint its records.
    fn move_files(
        &self,
        batch: &[(String, PathBuf)],
        connected: &HashSet<String>,
        rename: Rename,
    ) -> Vec<Outcome> {
        let mut g = self.inner.lock().unwrap();
        let used = look(&mut g);
        batch
            .iter()
            .map(|(id, file)| {
                let Some(seen) = &used else {
                    return Outcome::Skipped { retry: true };
                };
                let (target, owners, written) = match eligible(&g, seen, connected, id, file) {
                    Ok(eligible) => eligible,
                    Err(outcome) => return outcome,
                };
                // Its retention counts from now. Stamped before it arrives, so
                // that it is never in the archive with its old age.
                let moved = fs::create_dir_all(archive_dir(&g.home))
                    .and_then(|()| set_modified(file, SystemTime::now()))
                    .and_then(|()| {
                        rename(file, &target).inspect_err(|_| {
                            let _ = set_modified(file, written);
                        })
                    });
                match moved {
                    Ok(()) => {
                        repoint(&mut g, &owners, &target);
                        Outcome::Moved
                    }
                    Err(e) if e.kind() == ErrorKind::NotFound => Outcome::Gone,
                    Err(e) => Outcome::Failed(e),
                }
            })
            .collect()
    }

    /// Put the copy of `file` in its place in the archive and drop the source.
    fn place_copy(
        &self,
        id: &str,
        file: &Path,
        temp: &Path,
        copied: Stamp,
        connected: &HashSet<String>,
    ) -> Outcome {
        let mut g = self.inner.lock().unwrap();
        let Some(seen) = look(&mut g) else {
            return Outcome::Skipped { retry: true };
        };
        let (target, owners, _) = match eligible(&g, &seen, connected, id, file) {
            Ok(eligible) => eligible,
            Err(outcome) => return outcome,
        };
        if stamp_of(file).ok() != Some(copied) {
            return Outcome::Skipped { retry: true };
        }
        // The copy is a new file: its age already counts from now.
        if let Err(e) = fs::rename(temp, &target) {
            return Outcome::Failed(e);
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

/// What a hold finds before it moves anything.
struct Seen {
    used: InUse,
    /// The children with a file in the archive.
    archived: HashSet<String>,
}

/// `None`, logged, when what is in use cannot be told and so nothing may move.
/// Also when the archive has become a link.
fn look(g: &mut Inner) -> Option<Seen> {
    let archive = archive_dir(&g.home);
    if crate::gc::is_link(&archive) {
        return None;
    }
    let listed = match fs::read_dir(&archive) {
        Ok(entries) => entries.collect::<io::Result<Vec<_>>>(),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    };
    let seen = listed
        .map_err(|e| format!("{}: {e}", archive.display()))
        .and_then(|entries| {
            let archived = entries
                .iter()
                .filter_map(|e| child_id_of(&e.path()).map(str::to_string))
                .collect();
            in_use(g).map(|used| Seen { used, archived })
        });
    seen.inspect_err(|e| {
        crate::lifecycle::log_line(&g.home, &format!("session migration skipped: {e}"));
    })
    .ok()
}

/// Where `file` may be moved to now, the children whose records name it and
/// when it was written; or why not. Asked while the file is still there: a
/// recorded link to it no longer resolves once it has moved.
fn eligible(
    g: &Inner,
    seen: &Seen,
    connected: &HashSet<String>,
    id: &str,
    file: &Path,
) -> Result<(PathBuf, Vec<String>, SystemTime), Outcome> {
    let skip = |retry| Err(Outcome::Skipped { retry });
    let written = match fs::symlink_metadata(file) {
        // Moving a link would leave the conversation behind.
        Ok(meta) if !meta.is_file() => return skip(false),
        Ok(meta) => meta.modified(),
        Err(e) if e.kind() == ErrorKind::NotFound => return Err(Outcome::Gone),
        Err(_) => return skip(true),
    };
    let Some(real) = resolve(file) else {
        return skip(true);
    };
    let owners = seen.used.referenced.get(&real).cloned().unwrap_or_default();
    let busy = owners
        .iter()
        .map(String::as_str)
        .chain([id])
        .filter_map(|id| g.agents.get(id))
        .any(Agent::may_be_using_its_file);
    if busy || seen.used.open.contains(&real) {
        return skip(true);
    }
    if g.claims.holds(&real) {
        return skip(false);
    }
    // A connected extension that writes no `owner.json` is an old one, and
    // resumes its children by `--session-id` alone.
    let resumed_by_id = connected.iter().any(|sid| {
        let dir = g.home.join("sessions").join(sid);
        !dir.join("owner.json").exists() && dir.join("agents").join(format!("{id}.json")).exists()
    });
    if resumed_by_id {
        return skip(true);
    }
    // The child has moved on to another file: this one is not current.
    let current = g.agents.get(id).and_then(|a| a.session_file.as_deref());
    if current.is_some_and(|c| canonical(Path::new(c)) != real && Path::new(c).exists()) {
        return skip(false);
    }
    let Ok(written) = written else {
        return skip(true);
    };
    let age = SystemTime::now()
        .duration_since(written)
        .map_or(0, |age| age.as_millis() as u64);
    if age < QUIET_MS {
        return skip(true);
    }
    let Some(name) = file.file_name() else {
        return Err(Outcome::Gone);
    };
    let archive = archive_dir(&g.home);
    let target = archive.join(name);
    // Its own name among them: the name carries the id.
    if seen.archived.contains(id) {
        return skip(false);
    }
    Ok((target, owners, written))
}

/// Point the records of `owners` at `target`.
fn repoint(g: &mut Inner, owners: &[String], target: &Path) {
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
mod tests {
    use super::super::session_files::fixtures::*;
    use super::*;
    use crate::proto::now_ms;

    const A: &str = "ch_0000000a";
    const B: &str = "ch_0000000b";

    fn renamed(from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn across(_: &Path, _: &Path) -> io::Result<()> {
        Err(io::Error::from(ErrorKind::CrossesDevices))
    }

    fn run_with(
        fx: &Home,
        hosted: &Hosted,
        limit: usize,
        rename: Rename,
        connected: &[&str],
    ) -> Pass {
        let connected = connected.iter().map(|s| s.to_string()).collect();
        pass(&fx.home, limit, rename, &mut |f| {
            f(hosted, &connected);
            true
        })
    }

    fn run(fx: &Home, hosted: &Hosted) -> Pass {
        run_with(fx, hosted, MIGRATION_BATCH, renamed, &[])
    }

    fn archived(fx: &Home, file: &Path) -> PathBuf {
        archive_dir(&fx.home).join(file.file_name().unwrap())
    }

    fn assert_moved(fx: &Home, file: &Path) {
        let name = file.file_name().unwrap().to_str().unwrap();
        assert!(!file.exists(), "{name} still in place");
        let bytes = fs::read_to_string(archived(fx, file)).unwrap();
        assert_eq!(bytes, format!("conversation {name}"));
    }

    fn assert_untouched(fx: &Home, file: &Path) {
        assert!(file.exists(), "{}", file.display());
        let name = file.file_name().unwrap().to_str().unwrap();
        assert_eq!(
            fs::read_to_string(file).unwrap(),
            format!("conversation {name}")
        );
        assert!(!archived(fx, file).exists(), "{}", file.display());
    }

    fn age_ms(file: &Path) -> u64 {
        now_ms().saturating_sub(modified_ms(file).unwrap())
    }

    /// A parked child with its file, loaded, and what one pass does with it
    /// once `arrange` has had its say.
    fn kept_when(tag: &str, arrange: impl FnOnce(&Home, &Hosted, &Path)) -> Pass {
        let fx = Home::new(tag);
        let file = fx.child(A);
        let hosted = fx.load();
        arrange(&fx, &hosted, &file);
        let done = run(&fx, &hosted);
        assert!(done.moved.is_empty(), "{done:?}");
        assert_eq!(done.skipped, [A]);
        assert!(file.exists());
        assert!(!archived(&fx, &file).is_file() || fs::read(archived(&fx, &file)).unwrap() == b"x");
        done
    }

    fn set(hosted: &Hosted, change: impl FnOnce(&mut Agent)) {
        change(hosted.inner.lock().unwrap().agents.get_mut(A).unwrap());
    }

    #[test]
    fn a_parked_child_moves_with_its_record_and_is_dated_from_the_move() {
        let fx = Home::new("move");
        let old = fx.child(A);
        touch(&old, 90 * 24 * HOUR);
        let hosted = fx.load();

        assert_eq!(run(&fx, &hosted).moved, [A]);

        assert_moved(&fx, &old);
        let new = archived(&fx, &old);
        assert!(age_ms(&new) < HOUR, "S5: the age it had is not kept");
        assert_eq!(fx.recorded(A), text(&new));
        assert!(pending(&fx.home), "until a pass finds nothing");
        assert!(run(&fx, &hosted).moved.is_empty());
        assert!(!pending(&fx.home));
    }

    #[cfg(unix)]
    #[test]
    fn a_file_on_another_filesystem_is_copied_whole_and_dated_from_the_move() {
        use std::os::unix::fs::PermissionsExt;
        let fx = Home::new("copy");
        let old = fx.child(A);
        touch(&old, 90 * 24 * HOUR);
        let hosted = fx.load();

        let done = run_with(&fx, &hosted, MIGRATION_BATCH, across, &[]);

        assert_eq!(done.moved, [A]);
        assert_moved(&fx, &old);
        let new = archived(&fx, &old);
        assert!(age_ms(&new) < HOUR);
        let mode = fs::metadata(&new).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(fx.recorded(A), text(&new));
        assert_eq!(fs::read_dir(archive_dir(&fx.home)).unwrap().count(), 1);
    }

    #[test]
    fn a_copy_of_a_file_written_meanwhile_is_thrown_away() {
        let fx = Home::new("copy-changed");
        let file = fx.child(A);
        let hosted = fx.load();
        let mut holds = 0;

        let done = pass(&fx.home, MIGRATION_BATCH, across, &mut |f| {
            holds += 1;
            // The third hold places the copy.
            if holds == 3 {
                fs::write(&file, "more").unwrap();
                touch(&file, 2 * HOUR);
            }
            f(&hosted, &HashSet::new());
            true
        });

        assert!(done.moved.is_empty(), "{done:?}");
        assert_eq!(fs::read_to_string(&file).unwrap(), "more");
        assert_eq!(fs::read_dir(archive_dir(&fx.home)).unwrap().count(), 0);
        assert_eq!(fx.recorded(A), text(&file));
    }

    #[test]
    fn a_failed_move_leaves_the_file_as_it_was_and_is_tried_again() {
        let fx = Home::new("rename-fails");
        let old = fx.child(A);
        let written = fs::metadata(&old).unwrap().modified().unwrap();
        let hosted = fx.load();

        let denied: Rename = |_, _| Err(ErrorKind::PermissionDenied.into());
        let first = run_with(&fx, &hosted, MIGRATION_BATCH, denied, &[]);

        assert!(first.moved.is_empty(), "{first:?}");
        assert_untouched(&fx, &old);
        assert_eq!(fs::metadata(&old).unwrap().modified().unwrap(), written);
        assert!(pending(&fx.home));
        let log = fs::read_to_string(fx.home.join("manager.log")).unwrap();
        assert!(log.contains("cannot move"), "{log}");
        assert_eq!(run(&fx, &hosted).moved, [A]);
    }

    #[test]
    fn a_load_repoints_a_record_whose_file_had_already_moved() {
        let fx = Home::new("repoint");
        let old = fx.child(A);
        let kept = fx.child(B);
        // Renamed, then the daemon died before it persisted the record.
        fs::create_dir_all(archive_dir(&fx.home)).unwrap();
        fs::rename(&old, archived(&fx, &old)).unwrap();

        fx.load();

        assert_eq!(fx.recorded(A), text(&archived(&fx, &old)));
        assert_eq!(fx.recorded(B), text(&kept));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_not_moved() {
        let fx = Home::new("not-link");
        let actual = fx.file("--w-a--", "actual.jsonl");
        let link = actual.with_file_name(format!("2026-01-01_{A}.jsonl"));
        std::os::unix::fs::symlink("actual.jsonl", &link).unwrap();
        fx.record(A, &link);
        let hosted = fx.load();

        assert!(run(&fx, &hosted).moved.is_empty());

        assert_eq!(fs::read_link(&link).unwrap(), Path::new("actual.jsonl"));
        assert_untouched(&fx, &actual);
        assert_eq!(fx.recorded(A), text(&link));
    }

    /// Date the link itself, not what it leads to.
    #[cfg(unix)]
    fn date_link(link: &Path, age_ms: u64) {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(link.as_os_str().as_bytes()).unwrap();
        let seconds = now_ms() / 1_000 - age_ms / 1_000;
        let at = libc::timespec {
            tv_sec: seconds as libc::time_t,
            tv_nsec: 0,
        };
        // SAFETY: a NUL-terminated path and two timespecs that outlive the call.
        let done = unsafe {
            libc::utimensat(
                libc::AT_FDCWD,
                path.as_ptr(),
                [at, at].as_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        assert_eq!(done, 0, "{}", io::Error::last_os_error());
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_becomes_a_link_between_scan_and_move_stays() {
        let fx = Home::new("late-link");
        let file = fx.child(A);
        let hosted = fx.load();
        let mut holds = 0;

        let done = pass(&fx.home, MIGRATION_BATCH, renamed, &mut |f| {
            holds += 1;
            if holds == 2 {
                let kept = file.with_file_name("kept.jsonl");
                fs::rename(&file, &kept).unwrap();
                std::os::unix::fs::symlink(&kept, &file).unwrap();
                // As old as the file was, so that only its being a link
                // can hold it.
                date_link(&file, 2 * HOUR);
            }
            f(&hosted, &HashSet::new());
            true
        });

        assert!(done.moved.is_empty(), "{done:?}");
        assert!(fs::symlink_metadata(&file).unwrap().is_symlink());
    }

    #[test]
    fn the_file_of_a_live_child_is_not_moved() {
        kept_when("not-live", |_, hosted, _| {
            set(hosted, |a| a.residency = "warm".into());
        });
        kept_when("not-exited", |_, hosted, _| {
            set(hosted, |a| a.unexited = true);
        });
    }

    #[test]
    fn the_file_of_a_starting_child_is_not_moved() {
        kept_when("not-starting", |_, hosted, _| {
            set(hosted, |a| a.activity = "starting".into());
        });
    }

    #[test]
    fn a_file_another_child_is_being_started_on_is_not_moved() {
        kept_when("not-pinned", |_, hosted, file| {
            hosted.insert_warm_for_test(B, "p");
            let mut g = hosted.inner.lock().unwrap();
            let other = g.agents.get_mut(B).unwrap();
            other.residency = "parked".into();
            other.starting = true;
            other.pinned = Some(text(file));
        });
    }

    #[test]
    fn the_file_of_a_child_a_user_controls_is_not_moved() {
        for driver in ["user", "external"] {
            kept_when(driver, |_, hosted, _| {
                set(hosted, |a| a.driver = driver.into());
            });
        }
    }

    #[test]
    fn a_file_a_connection_has_open_is_not_moved() {
        // A hosted child's own registration claims nothing and still counts.
        kept_when("not-open", |_, hosted, file| {
            hosted.open_session(7, "s", &text(file), true);
        });
    }

    #[test]
    fn a_claimed_file_is_not_moved_nor_come_back_for() {
        let fx = Home::new("not-claimed");
        let file = fx.child(A);
        let hosted = fx.load();
        hosted.open_session(7, "user", &text(&file), false);
        hosted.drop_conn(7);

        assert!(run(&fx, &hosted).moved.is_empty());

        assert_untouched(&fx, &file);
        assert!(!pending(&fx.home));
    }

    #[test]
    fn a_child_an_old_extension_holds_keeps_its_file() {
        let fx = Home::new("not-old");
        let file = fx.child(A);
        let session = fx.home.join("sessions/s1");
        fs::create_dir_all(session.join("agents")).unwrap();
        fs::write(session.join(format!("agents/{A}.json")), "{}").unwrap();
        let hosted = fx.load();
        let pass = || run_with(&fx, &hosted, MIGRATION_BATCH, renamed, &["s1"]);

        assert!(pass().moved.is_empty());
        assert_untouched(&fx, &file);
        fs::write(session.join("owner.json"), "{}").unwrap();
        assert_eq!(pass().moved, [A]);
    }

    #[test]
    fn a_file_the_record_has_left_for_another_is_not_moved() {
        let fx = Home::new("not-current");
        let stale = fx.file("--w-a--", &format!("2025-01-01_{A}.jsonl"));
        let current = fx.file("--w-b--", "current.jsonl");
        fx.record(A, &current);
        let hosted = fx.load();
        // Only the record of the other child names the directory.
        note_directories(&fx.home, [stale.clone()].into_iter());

        assert!(run(&fx, &hosted).moved.is_empty());

        assert_untouched(&fx, &stale);
    }

    #[test]
    fn a_file_written_within_the_hour_is_not_moved() {
        kept_when("not-quiet", |_, _, file| touch(file, HOUR - 60_000));
    }

    #[test]
    fn a_name_the_archive_has_is_not_written_over() {
        kept_when("not-name", |fx, _, file| {
            fs::create_dir_all(archive_dir(&fx.home)).unwrap();
            fs::write(archived(fx, file), "x").unwrap();
        });
    }

    #[test]
    fn a_child_with_a_file_in_the_archive_gets_no_second_one() {
        kept_when("not-id", |fx, _, _| {
            fs::create_dir_all(archive_dir(&fx.home)).unwrap();
            let other = archive_dir(&fx.home).join(format!("2026-02-02_{A}.jsonl"));
            fs::write(other, "x").unwrap();
        });
    }

    /// An older file of a child must not reach the archive ahead of the
    /// current one.
    #[test]
    fn a_stale_duplicate_never_overtakes_the_current_file() {
        let fx = Home::new("duplicate");
        let current = fx.child(A);
        touch(&current, HOUR / 2);
        let stale = fx.file("--w-b--", &format!("2025-01-01_{A}.jsonl"));
        let hosted = fx.load();

        assert!(run(&fx, &hosted).moved.is_empty());
        assert_untouched(&fx, &current);
        assert_untouched(&fx, &stale);
        touch(&current, 2 * HOUR);
        assert_eq!(run(&fx, &hosted).moved, [A]);
        assert_moved(&fx, &current);
        assert_untouched(&fx, &stale);
    }

    #[test]
    fn only_child_files_in_pis_directories_are_taken() {
        let fx = Home::new("scan");
        fx.child(A);
        let sibling = fx.file("--w-b--", "2026-01-01_ch_0000000e.jsonl");
        fs::create_dir_all(fx.root.join("backups")).unwrap();
        let others = [
            ("backups", "2026-01-01_ch_0000000f.jsonl"),
            ("--w-b--", "2026-01-01_0199aaaa-bbbb.jsonl"),
            ("--w-b--", "2026-01-01_ch_0000000.jsonl"),
            ("--w-b--", "2026-01-01_ch_0000000F.jsonl"),
            ("--w-b--", "2026-01-01-ch_0000000f.jsonl"),
            ("--w-b--", "2026-01-01_ch_0000000f.jsonl.bak"),
        ]
        .map(|(dir, name)| fx.file(dir, name));
        let hosted = fx.load();

        assert_eq!(run(&fx, &hosted).moved, [A, "ch_0000000e"]);

        assert_moved(&fx, &sibling);
        for file in &others {
            assert_untouched(&fx, file);
        }
    }

    #[test]
    fn a_pass_moves_no_more_than_its_limit() {
        let fx = Home::new("limit");
        for i in 0..150 {
            fx.child(&format!("ch_{i:08x}"));
        }
        let hosted = fx.load();

        let first = run_with(&fx, &hosted, 100, renamed, &[]);

        assert_eq!(first.moved.len(), 100);
        assert!(pending(&fx.home));
        assert_eq!(run(&fx, &hosted).moved.len(), 50);
    }

    /// Records are reclaimed from the first start on.
    #[test]
    fn a_restart_after_the_records_are_gone_still_migrates() {
        let fx = Home::new("restart");
        let file = fx.child(A);
        fx.load();
        fs::remove_file(fx.home.join(format!("agents/{A}.json"))).unwrap();

        assert_eq!(run(&fx, &fx.load()).moved, [A]);

        assert_moved(&fx, &file);
    }

    #[cfg(unix)]
    #[test]
    fn a_directory_that_cannot_be_read_is_come_back_to() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: a plain query.
        if unsafe { libc::geteuid() } == 0 {
            return; // root ignores directory modes
        }
        let fx = Home::new("unreadable");
        let file = fx.child(A);
        let hosted = fx.load();
        let mode = |mode| fs::set_permissions(&fx.root, fs::Permissions::from_mode(mode)).unwrap();

        mode(0o000);
        let blocked = run(&fx, &hosted);
        mode(0o755);

        assert!(blocked.moved.is_empty());
        assert!(pending(&fx.home));
        assert_untouched(&fx, &file);
    }

    #[cfg(unix)]
    #[test]
    fn nothing_moves_while_a_path_or_the_claims_cannot_be_read() {
        let fx = Home::new("unsure");
        let file = fx.child(A);
        let hosted = fx.load();
        let (a, b) = (fx.home.join("a.jsonl"), fx.home.join("b.jsonl"));
        std::os::unix::fs::symlink(&b, &a).unwrap();
        std::os::unix::fs::symlink(&a, &b).unwrap();
        hosted.open_session(7, "user", &text(&a), false);
        assert!(run(&fx, &hosted).moved.is_empty());
        hosted.drop_conn(7);

        fs::write(fx.home.join("claimed-sessions.json"), "{").unwrap();
        assert!(run(&fx, &hosted).moved.is_empty());
        assert_untouched(&fx, &file);
        assert!(pending(&fx.home));

        fs::remove_file(fx.home.join("claimed-sessions.json")).unwrap();
        assert_eq!(run(&fx, &hosted).moved, [A]);
    }

    #[cfg(unix)]
    #[test]
    fn nothing_moves_into_an_archive_that_is_a_link() {
        let fx = Home::new("linked-archive");
        let file = fx.child(A);
        let hosted = fx.load();
        let elsewhere = fx.home.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, archive_dir(&fx.home)).unwrap();

        assert!(run(&fx, &hosted).moved.is_empty());
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
        assert!(file.exists());

        // Becoming one between the scan and the move.
        fs::remove_file(archive_dir(&fx.home)).unwrap();
        for rename in [renamed as Rename, across] {
            let mut holds = 0;
            let done = pass(&fx.home, MIGRATION_BATCH, rename, &mut |f| {
                holds += 1;
                if holds == 2 {
                    std::os::unix::fs::symlink(&elsewhere, archive_dir(&fx.home)).unwrap();
                }
                f(&hosted, &HashSet::new());
                true
            });
            assert!(done.moved.is_empty(), "{done:?}");
            assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
            assert!(file.exists());
            fs::remove_file(archive_dir(&fx.home)).unwrap();
        }
    }
}
