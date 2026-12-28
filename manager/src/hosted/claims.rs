//! The session files a user's pi has opened, kept in
//! `<home>/claimed-sessions.json`. A claim outlives the control record that
//! first carried it: a claimed file is never moved or deleted by the daemon,
//! and its entry goes only with the file, once no connected pi has it open
//! (pi may say what it has open before it has written it).

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// `path` with symlinked spellings (macOS `/var`, `/private/var`) resolved. A
/// file that does not exist yet resolves through the nearest directory that
/// does, so its spelling stays the same once it and its directory appear.
pub(crate) fn canonical(path: &Path) -> PathBuf {
    path.ancestors()
        .find_map(|known| {
            let real = known.canonicalize().ok()?;
            let rest = path.strip_prefix(known).ok()?;
            // Joining nothing would add a separator.
            Some(if rest.as_os_str().is_empty() {
                real
            } else {
                real.join(rest)
            })
        })
        .unwrap_or_else(|| path.to_path_buf())
}

pub(super) struct Claims {
    path: PathBuf,
    files: BTreeSet<PathBuf>,
    /// The last [`Claims::sync`] read and wrote the set. Until then the
    /// control records are the only copy of a claim, and stay.
    pub(super) durable: bool,
}

impl Claims {
    pub(super) fn new(home: &Path) -> Claims {
        Claims {
            path: home.join("claimed-sessions.json"),
            files: BTreeSet::new(),
            durable: true,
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
    /// the caller must not move or delete any session file.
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
        self.files.retain(|f| {
            open.contains(f.as_path())
                || !matches!(fs::symlink_metadata(f), Err(e) if e.kind() == ErrorKind::NotFound)
        });
        if self.files == on_disk {
            return Ok(());
        }
        let bytes = serde_json::to_vec(&self.files).map_err(|e| failed(&e))?;
        let tmp = self
            .path
            .with_extension(format!("tmp.{}", std::process::id()));
        fs::write(&tmp, bytes)
            .and_then(|()| fs::rename(&tmp, &self.path))
            .map_err(|e| failed(&e))
    }
}
