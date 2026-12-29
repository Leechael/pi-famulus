//! Which conversation a child's process is started on, for a request that
//! says what its text assumes: the `conversation` field of `agent_spawn` and
//! `agent_input`.

use super::claims::canonical;
use super::session_files::{child_id_of, session_flag};
use crate::proto::{ProtoError, E_BAD_REQUEST, E_NO_SESSION, E_SESSION_EXISTS};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// What the caller's text assumes of the child's conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conversation {
    /// It goes on from the conversation the child already has.
    Required,
    /// It carries the whole task: there must be no conversation yet.
    Fresh,
    /// The path for callers that do not state their intent: an extension
    /// older than the field. What is started is decided as it was before it.
    Unsaid,
}

impl Conversation {
    pub fn parse(field: Option<&str>) -> Result<Self, ProtoError> {
        match field {
            None => Ok(Conversation::Unsaid),
            Some("required") => Ok(Conversation::Required),
            Some("fresh") => Ok(Conversation::Fresh),
            Some(other) => Err(ProtoError::new(
                E_BAD_REQUEST,
                format!("unknown conversation {other:?}: \"required\" or \"fresh\""),
            )),
        }
    }

    fn refusal(self, why: impl std::fmt::Display) -> ProtoError {
        let code = match self {
            Conversation::Fresh => E_SESSION_EXISTS,
            _ => E_NO_SESSION,
        };
        ProtoError::new(code, format!("{why}; nothing was started or sent"))
    }
}

/// Whether there is a conversation under one name.
enum Presence {
    /// In this file.
    Holds(String),
    /// Proven: not found, or a regular file of length zero.
    Absent,
    /// It cannot be told, for this reason.
    Unknown(String),
}

/// Whether `path` is a file with content. `Err`: it proves nothing either way.
fn has_content(path: &Path) -> Result<bool, String> {
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() => Ok(meta.len() > 0),
        Ok(_) => Err(format!("{} is not a regular file", path.display())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// The conversation `name` means: where it is, or, when nothing is there,
/// under the same file name in the archive, where migration moves a file.
fn find(cwd: &str, archive: &Path, name: &str) -> Presence {
    let own = Path::new(cwd).join(name);
    match has_content(&own) {
        Ok(true) => return Presence::Holds(name.to_string()),
        Err(why) => return Presence::Unknown(why),
        Ok(false) => {}
    }
    let Some(moved) = own.file_name().map(|base| archive.join(base)) else {
        return Presence::Absent;
    };
    match has_content(&moved) {
        Ok(true) => Presence::Holds(moved.to_string_lossy().into_owned()),
        Ok(false) => Presence::Absent,
        Err(why) => Presence::Unknown(why),
    }
}

/// The files the archive has under the id of `child_id`, one of which pi opens
/// when it is started by id. Reads the whole directory: not under the lock.
pub(super) fn archived(archive: &Path, child_id: &str) -> Result<Vec<PathBuf>, String> {
    let failed = |e: std::io::Error| format!("{}: {e}", archive.display());
    let entries = match fs::read_dir(archive) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(failed(e)),
    };
    let mut found = Vec::new();
    for entry in entries {
        let path = entry.map_err(failed)?.path();
        if child_id_of(&path) == Some(child_id) {
            found.push(path);
        }
    }
    Ok(found)
}

/// Refuses a request that names, with `session_file` and with `--session`, two
/// different conversations that exist.
pub(super) fn one_conversation(
    cwd: &str,
    archive: &Path,
    named: Option<&str>,
    argv_named: Option<&str>,
) -> Result<(), ProtoError> {
    let (Some(named), Some(argv_named)) = (named, argv_named) else {
        return Ok(());
    };
    match (find(cwd, archive, named), find(cwd, archive, argv_named)) {
        (Presence::Holds(a), Presence::Holds(b)) if !same_file(cwd, &a, &b) => Err(two(&a, &b)),
        _ => Ok(()),
    }
}

fn same_file(cwd: &str, a: &str, b: &str) -> bool {
    let real = |file: &str| canonical(&Path::new(cwd).join(file));
    real(a) == real(b)
}

fn two(a: &str, b: &str) -> ProtoError {
    ProtoError::new(
        E_BAD_REQUEST,
        format!("two different conversations are named: {a} and {b}"),
    )
}

/// What the choice is made from. Relative names are under `cwd`.
pub(super) struct Names<'a> {
    pub(super) cwd: &'a str,
    pub(super) archive: &'a Path,
    /// The file the control record names.
    pub(super) recorded: Option<&'a str>,
    /// The request's `session_file`.
    pub(super) named: Option<&'a str>,
    /// The `--session` of the arguments.
    pub(super) argv_named: Option<&'a str>,
    /// The arguments are this request's own, not ones kept from an earlier
    /// one: they may not name another conversation than the record's.
    pub(super) requested: bool,
}

/// The file to open, or `None` to start a new conversation. `archived`: what
/// [`archived`] said of the child.
pub(super) fn choose(
    conversation: Conversation,
    names: &Names,
    archived: &Result<Vec<PathBuf>, String>,
) -> Result<Option<String>, ProtoError> {
    let Names {
        cwd,
        archive,
        recorded,
        named,
        argv_named,
        requested,
    } = *names;
    let mut chosen: Option<String> = None;
    for name in [recorded, named, argv_named].into_iter().flatten() {
        match find(cwd, archive, name) {
            Presence::Holds(file) => match &chosen {
                None => chosen = Some(file),
                Some(first) if requested && !same_file(cwd, first, &file) => {
                    return Err(two(first, &file))
                }
                Some(_) => {}
            },
            Presence::Unknown(why) if chosen.is_none() => {
                return Err(conversation.refusal(format!(
                    "cannot tell whether the child has a conversation ({why})"
                )))
            }
            _ => {}
        }
    }
    if conversation != Conversation::Fresh {
        return match chosen {
            Some(file) => Ok(Some(file)),
            None => Err(conversation.refusal("the child has no conversation to go on from")),
        };
    }
    let exists = |file: &dyn std::fmt::Display| {
        conversation.refusal(format!("the child already has a conversation ({file})"))
    };
    if let Some(file) = chosen {
        return Err(exists(&file));
    }
    let unknown = |why: &str| {
        conversation.refusal(format!(
            "cannot tell whether the child has a conversation ({why})"
        ))
    };
    for file in archived.as_ref().map_err(|why| unknown(why))? {
        if has_content(file).map_err(|why| unknown(&why))? {
            return Err(exists(&file.display()));
        }
    }
    Ok(None)
}

/// Whether a start with `argv` as they are, for a caller that states nothing,
/// is on a file with content: the one `--session` names, else the recorded one
/// or, with that gone, one the archive has for the child.
pub(super) fn starts_on_content(
    cwd: &str,
    argv: &[String],
    recorded: Option<&str>,
    archived: &Result<Vec<PathBuf>, String>,
) -> bool {
    let holds = |file: &str| has_content(&Path::new(cwd).join(file));
    if let Some(file) = session_flag(argv) {
        return holds(file) == Ok(true);
    }
    match recorded.map(holds) {
        Some(Ok(true)) => true,
        Some(Ok(false)) | None => archived
            .iter()
            .flatten()
            .any(|file| has_content(file) == Ok(true)),
        Some(Err(_)) => false,
    }
}
