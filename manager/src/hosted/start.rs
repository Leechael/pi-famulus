//! What a start of a child's process does with its conversation, decided once,
//! before anything is changed, and carried out as decided.

use super::claims::canonical;
use crate::proto::{ProtoError, E_BAD_REQUEST, E_NO_SESSION, E_SESSION_EXISTS};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// What the caller's prompt assumes of the child's conversation: the
/// `conversation` field of `agent_spawn` and `agent_input`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conversation {
    /// The prompt needs the conversation the child already has.
    Required,
    /// The prompt carries the whole task: there must be no conversation yet.
    Fresh,
    /// No field. Only an older extension, or a request that sends the child
    /// nothing to work on. Ambiguous by nature: a `--session-id`-only request
    /// does not tell whether its prompt carries the task, so the form of the
    /// request decides, and a message alone can reach a child that never
    /// replied and is started anew.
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
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Plan {
    /// pi opens exactly `file`. `instead_of`: a name the request gave that is
    /// not the one opened.
    Open {
        file: String,
        instead_of: Option<String>,
    },
    /// There is no conversation to keep. `lost`: a name for one holds nothing
    /// and is taken out of what is started and kept.
    Launch { lost: bool },
}

/// What a start is decided from. Relative names are under `cwd`.
pub(super) struct Facts<'a> {
    pub(super) cwd: &'a str,
    pub(super) archive: &'a Path,
    pub(super) had_turn: bool,
    /// The file the control record names.
    pub(super) recorded: Option<&'a str>,
    /// The request's `session_file` and `--session`, or the ones the daemon
    /// kept of an earlier request.
    pub(super) named: Option<&'a str>,
    pub(super) argv_named: Option<&'a str>,
    /// The two names are this request's own.
    pub(super) requested: bool,
}

/// Whether there is a conversation under one name.
pub(super) enum Presence {
    /// In this file.
    Holds(String),
    /// Proved: nothing, or a zero-length file, over which pi starts anew.
    Absent,
    /// It cannot be told, for this reason.
    Unknown(String),
}

/// Only a clean "not found" and an empty regular file prove absence.
fn look(path: &Path) -> Result<bool, String> {
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() => Ok(meta.len() > 0),
        Ok(_) => Err(format!("{} is not a regular file", path.display())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// The conversation `name` means: at its own path, or, when nothing is there,
/// under the same file name in the archive, where migration moves a file.
pub(super) fn find(cwd: &str, archive: &Path, name: &str) -> Presence {
    let own = Path::new(cwd).join(name);
    match look(&own) {
        Ok(true) => return Presence::Holds(name.to_string()),
        Err(why) => return Presence::Unknown(why),
        Ok(false) => {}
    }
    let Some(moved) = own.file_name().map(|base| archive.join(base)) else {
        return Presence::Absent;
    };
    match look(&moved) {
        Ok(true) => Presence::Holds(moved.to_string_lossy().into_owned()),
        Ok(false) => Presence::Absent,
        Err(why) => Presence::Unknown(why),
    }
}

/// Every place the file `name` may mean, for the open-file check.
pub(super) fn places(cwd: &str, archive: &Path, name: &str) -> impl Iterator<Item = PathBuf> {
    let own = Path::new(cwd).join(name);
    let moved = own.file_name().map(|base| archive.join(base));
    [Some(own), moved].into_iter().flatten()
}

fn unreadable(why: String) -> ProtoError {
    ProtoError::new(
        E_BAD_REQUEST,
        format!("cannot tell whether a conversation exists ({why}); nothing was started or sent"),
    )
}

fn exists(what: impl std::fmt::Display) -> ProtoError {
    ProtoError::new(
        E_SESSION_EXISTS,
        format!("the child already has a conversation ({what}); it is not given its task again"),
    )
}

/// The refusal of a fresh prompt unless there is proof that the child has no
/// conversation: no turn, and nothing under any of `names`.
pub(super) fn no_history<'a>(
    cwd: &str,
    archive: &Path,
    had_turn: bool,
    names: impl IntoIterator<Item = Option<&'a str>>,
) -> Result<(), ProtoError> {
    if had_turn {
        return Err(exists("it has had a turn"));
    }
    for name in names.into_iter().flatten() {
        match find(cwd, archive, name) {
            Presence::Holds(file) => return Err(exists(file)),
            Presence::Unknown(why) => return Err(unreadable(why)),
            Presence::Absent => {}
        }
    }
    Ok(())
}

pub(super) fn decide(intent: Conversation, facts: &Facts) -> Result<Plan, ProtoError> {
    let Facts {
        cwd,
        archive,
        had_turn,
        recorded,
        named,
        argv_named,
        requested,
    } = *facts;
    // Any name kept for a launch is one that holds nothing.
    let lost = recorded.is_some() || named.is_some() || argv_named.is_some();
    if intent == Conversation::Fresh {
        if requested && (named.is_some() || argv_named.is_some()) {
            return Err(ProtoError::new(
                E_BAD_REQUEST,
                "a fresh conversation cannot name a session file",
            ));
        }
        no_history(cwd, archive, had_turn, [recorded, named, argv_named])?;
        return Ok(Plan::Launch { lost });
    }

    let refused = |name: Option<&str>| {
        let code = match intent {
            Conversation::Required => E_NO_SESSION,
            _ => E_BAD_REQUEST,
        };
        ProtoError::new(
            code,
            match name {
                Some(name) => format!("session file {name} is gone or empty and not in the archive; not starting an empty session"),
                None => "the child has no session file on record; not starting an empty session".into(),
            },
        )
    };
    let real = |file: &str| canonical(&Path::new(cwd).join(file));
    let on_record = match recorded.map(|r| (r, find(cwd, archive, r))) {
        Some((_, Presence::Unknown(why))) => return Err(unreadable(why)),
        Some((_, Presence::Holds(file))) => Some(file),
        Some((name, Presence::Absent)) if had_turn => return Err(refused(Some(name))),
        _ => None,
    };
    // A name of a record's file that is lost and never held a turn names
    // nothing: another name the request has still counts.
    let gone = recorded.filter(|_| on_record.is_none());
    let asked = [named, argv_named]
        .into_iter()
        .flatten()
        .find(|name| !gone.is_some_and(|g| names_same_place(cwd, archive, g, name)))
        // A request that named only the lost file still asked for it.
        .or_else(|| named.or(argv_named).filter(|_| requested));

    if let Some(file) = on_record {
        let other = asked.filter(|_| requested).map(|name| {
            (
                name,
                match find(cwd, archive, name) {
                    Presence::Holds(found) => real(&found) == real(&file),
                    // Names no conversation, so disagrees with none.
                    _ => true,
                },
            )
        });
        if let Some((name, false)) = other {
            return Err(ProtoError::new(
                E_BAD_REQUEST,
                format!("the request names the session file {name}, but the child's record names {file}: two different conversations"),
            ));
        }
        let instead_of = asked
            .filter(|name| requested && real(name) != real(&file))
            .map(str::to_string);
        return Ok(Plan::Open { file, instead_of });
    }

    if let Some(name) = asked {
        match find(cwd, archive, name) {
            Presence::Holds(file) => {
                return Ok(Plan::Open {
                    file,
                    instead_of: None,
                })
            }
            Presence::Unknown(why) => return Err(unreadable(why)),
            // What the daemon alone holds does not fail a request that names
            // nothing, for a child with no conversation.
            Presence::Absent if intent == Conversation::Required || requested || had_turn => {
                return Err(refused(Some(name)))
            }
            Presence::Absent => {}
        }
    } else if intent == Conversation::Required || had_turn {
        return Err(refused(recorded));
    }
    Ok(Plan::Launch { lost })
}

/// Whether `name` means the lost file `file`: the same path, or the one
/// [`find`] would look for in the archive instead.
fn names_same_place(cwd: &str, archive: &Path, file: &str, name: &str) -> bool {
    let name = canonical(&Path::new(cwd).join(name));
    places(cwd, archive, file).any(|place| canonical(&place) == name)
}
