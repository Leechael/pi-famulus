//! The session files a user's pi has opened, kept in
//! `<home>/claimed-sessions.json`. A claim outlives the control record that
//! first carried it: a claimed file is never moved or deleted by the daemon,
//! and its entry goes only with the file, once no connected pi has it open
//! (pi may say what it has open before it has written it).

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// How many links [`resolve`] follows before it calls the chain a loop.
const LINK_HOPS: usize = 40;

/// The file `path` leads to: every symlinked spelling resolved, links to a
/// file that is not there included. What does not exist yet resolves through
/// the nearest directory that does, so its spelling stays the same once it and
/// its directory appear. `None`: it cannot be told (a loop, a directory that
/// cannot be searched).
pub(crate) fn resolve(path: &Path) -> Option<PathBuf> {
    // Joining nothing would add a separator.
    let join = |base: PathBuf, rest: &Path| match rest.as_os_str().is_empty() {
        true => base,
        false => base.join(rest),
    };
    let absent = |e: &std::io::Error| e.kind() == ErrorKind::NotFound;
    let mut path = path.to_path_buf();
    for _ in 0..=LINK_HOPS {
        match path.canonicalize() {
            Ok(real) => return Some(real),
            Err(e) if !absent(&e) => return None,
            Err(_) => {}
        }
        let mut known = None;
        for above in path.ancestors().skip(1) {
            match above.canonicalize() {
                Ok(real) => {
                    known = Some((above, real));
                    break;
                }
                Err(e) if !absent(&e) => return None,
                Err(_) => {}
            }
        }
        let Some((above, real)) = known else {
            return Some(path);
        };
        let mut rest = path.strip_prefix(above).ok()?.components();
        let next = real.join(rest.next()?);
        match fs::symlink_metadata(&next) {
            // To a target that is not there, or through a directory that is not.
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = real.join(fs::read_link(&next).ok()?);
                path = join(target, rest.as_path());
            }
            Err(e) if absent(&e) => return Some(join(next, rest.as_path())),
            _ => return None,
        }
    }
    None
}

/// [`resolve`], or `path` as spelled where that cannot be told. Only for
/// comparisons; whoever deletes or moves asks [`Claims::sync`] first.
pub(crate) fn canonical(path: &Path) -> PathBuf {
    resolve(path).unwrap_or_else(|| path.to_path_buf())
}

pub(super) struct Claims {
    path: PathBuf,
    files: BTreeSet<PathBuf>,
    /// The last [`Claims::sync`] read and wrote the set. Until then the
    /// control records are the only copy of a claim, and stay.
    pub(super) durable: bool,
    /// Entries of files that are gone are dropped only once pi sessions have
    /// had time to reconnect and say what they have open: until then the
    /// set of open files says nothing.
    pub(super) prune: bool,
}

impl Claims {
    pub(super) fn new(home: &Path) -> Claims {
        Claims {
            path: home.join("claimed-sessions.json"),
            files: BTreeSet::new(),
            durable: true,
            prune: false,
        }
    }

    pub(super) fn add(&mut self, file: &Path) {
        self.files.insert(canonical(file));
    }

    pub(super) fn holds(&self, file: &Path) -> bool {
        self.files.contains(&canonical(file))
    }

    /// Merge with the set on disk, drop the files that are gone and not in
    /// `open` (the files connected pis have open) and write it back. `Err`:
    /// the caller must not move or delete any session file, also when the set
    /// was saved but where a claim leads cannot be told.
    pub(super) fn sync(&mut self, open: &HashSet<&Path>) -> Result<BTreeSet<PathBuf>, String> {
        let done = self.merge(open);
        self.durable = done.is_ok();
        done.map(|()| self.files.clone())
    }

    fn merge(&mut self, open: &HashSet<&Path>) -> Result<(), String> {
        let failed = |e: &dyn std::fmt::Display| format!("{}: {e}", self.path.display());
        let on_disk: BTreeSet<PathBuf> = match fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| failed(&e))?,
            Err(e) if e.kind() == ErrorKind::NotFound => BTreeSet::new(),
            Err(e) => return Err(failed(&e)),
        };
        self.files.extend(on_disk.iter().cloned());
        // An earlier daemon kept the spelling of a link to a file not yet
        // there, and a claimed file may since have become a link.
        let mut unsure = None;
        let targets: Vec<PathBuf> = self
            .files
            .iter()
            .filter_map(|f| {
                let target = resolve(f);
                if target.is_none() {
                    unsure = Some(f.clone());
                }
                target
            })
            .collect();
        self.files.extend(targets);
        if self.prune {
            self.files.retain(|f| {
                open.contains(f.as_path())
                    || !matches!(fs::symlink_metadata(f), Err(e) if e.kind() == ErrorKind::NotFound)
            });
        }
        let unsure = match unsure {
            Some(file) => Err(format!("cannot tell what {} leads to", file.display())),
            None => Ok(()),
        };
        if self.files == on_disk {
            return unsure;
        }
        let bytes = serde_json::to_vec(&self.files).map_err(|e| failed(&e))?;
        let tmp = self
            .path
            .with_extension(format!("tmp.{}", std::process::id()));
        fs::write(&tmp, bytes)
            .and_then(|()| fs::rename(&tmp, &self.path))
            .map_err(|e| failed(&e))?;
        unsure
    }
}
