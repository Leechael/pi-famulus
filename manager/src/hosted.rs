//! Hosted subagents: one `pi --mode rpc` process per child, owned by the daemon.
//!
//! The daemon frames nothing of the conversation. It tracks residency from
//! three signals (`agent_start`, `agent_settled`, process exit) plus the
//! retention timer, and it moves JSONL between the extension and the child.

mod claims;
mod session_files;
pub mod session_migration;
mod start;

use crate::proto::{self, now_ms, EventKind, ProtoError, E_BAD_REQUEST, E_FORBIDDEN, E_NOT_FOUND};
use crate::task;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

pub use start::Conversation;

const USER_DRIVER_MS: u64 = 10 * 60 * 1000;
const DECISION_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
/// How long the output of a process that has exited is read for.
const OUTPUT_DRAIN: Duration = Duration::from_secs(2);
/// How long a parked child's process has to exit on its closed stdin.
const PARK_EXIT_MS: u64 = 30_000;
/// Most of a child's stderr that is kept.
const STDERR_KEPT: usize = 4000;
/// How long a child's process has to exit on its closed stdin before an
/// upgrade ends it: well inside the time the upgrade's quiesce has.
const UPGRADE_EXIT_GRACE: Duration = Duration::from_secs(2);
/// Most control records removed per hold of the agents lock.
const RECLAIM_BATCH: usize = 64;
/// Numbers the processes started for children. One counter for all of them,
/// so a number is never given twice: not even to a child whose record was
/// reclaimed and built again.
static NEXT_PROCESS: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
pub struct Hosted {
    inner: Arc<Mutex<Inner>>,
    notices: mpsc::UnboundedSender<Notice>,
}

pub struct Notice {
    pub parent_session: String,
    pub child_id: String,
    pub event: EventKind,
    /// The process this tells of; `None` when it is not one process's news.
    pub process: Option<u64>,
}

struct Inner {
    home: PathBuf,
    agents: HashMap<String, Agent>,
    by_file: HashMap<String, String>,
    /// The session file each connection named in its Hello.
    open_files: HashMap<u64, session_files::OpenFile>,
    claims: claims::Claims,
    /// Parent sessions whose disconnect abort is waiting for reconnect.
    parent_close: HashMap<String, u64>,
}

struct Agent {
    child_id: String,
    parent_session: String,
    run_id: String,
    name: String,
    token: String,
    argv: Vec<String>,
    cwd: String,
    env: HashMap<String, String>,
    residency: String,
    activity: String,
    driver: String,
    /// The connections of the pis that have this child while `driver` is
    /// external, the latest last, and the parent it goes back to.
    claimers: Vec<(u64, String)>,
    claimed_from: Option<String>,
    pid: u32,
    session_file: Option<String>,
    /// A process is being started and has not said which file it has open.
    starting: bool,
    /// The file that start was told to open with `--session`.
    pinned: Option<String>,
    /// The files of the starts waiting for the previous process to exit.
    awaited: Vec<String>,
    pi_session_id: Option<String>,
    cache_expires_at: Option<u64>,
    cache_lifetime_ms: Option<u64>,
    cache_tier: Option<String>,
    pi_version: Option<String>,
    idle_since: Option<u64>,
    last_user_ms: Option<u64>,
    user_spoke: bool,
    /// Prompts a user typed that pi has not answered: one it accepts attaches
    /// the user.
    user_input: HashSet<String>,
    /// That process has a conversation: it was started on a file with
    /// content, or pi has accepted an input from it, or it has had a turn.
    converses: bool,
    /// Inputs sent to a process with no conversation that pi has not answered.
    unanswered: HashSet<String>,
    last_text: String,
    /// completed / aborted / failed; None while a turn is in flight.
    last_settle: Option<String>,
    child_conn: Option<u64>,
    watchers: HashSet<u64>,
    stdin: Option<mpsc::UnboundedSender<String>>,
    pending: HashMap<String, oneshot::Sender<Value>>,
    comms: HashMap<String, oneshot::Sender<String>>,
    stderr: String,
    /// The number of the last process started for this child (0: none). Only
    /// that process's output, exit and notices are the child's.
    process: u64,
    /// When that process was started.
    process_since: u64,
    /// That process has not yet exited and had its output read. No other is
    /// started for this child until it has.
    unexited: bool,
    /// Sent: that process's group is to be ended.
    end: Option<oneshot::Sender<()>>,
    /// Parked: when, on the daemon clock, the process is ended if it is still
    /// there.
    end_due: Option<u64>,
    /// Parked while that process was starting or in a turn, and the turn has
    /// not ended since.
    winding_down: bool,
    /// Connections that earlier processes of this child opened.
    retired_conns: HashSet<u64>,
    park_scheduled: bool,
}

/// What a request for a start says about the child's conversation.
struct Asked {
    session_file: Option<String>,
    conversation: Conversation,
    /// The names in it are this request's, not kept from an earlier one.
    requested: bool,
}

struct Limits {
    idle_min: u64,
    grace: u64,
    idle_max: u64,
    max_warm: usize,
}

#[derive(Serialize, Deserialize)]
struct DiskAgent {
    child_id: String,
    parent_session: String,
    run_id: String,
    name: String,
    token: String,
    argv: Vec<String>,
    cwd: String,
    #[serde(default)]
    env: HashMap<String, String>,
    residency: String,
    activity: String,
    driver: String,
    session_file: Option<String>,
    pi_session_id: Option<String>,
    cache_expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cache_lifetime_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pi_version: Option<String>,
    /// When the child was last parked or finished a turn. Missing from a
    /// record written by an earlier version: its mtime stands in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    idle_since: Option<u64>,
    last_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_settle: Option<String>,
}

impl Hosted {
    pub fn new(home: PathBuf, notices: mpsc::UnboundedSender<Notice>) -> Self {
        let hosted = Hosted {
            inner: Arc::new(Mutex::new(Inner {
                home: home.clone(),
                agents: HashMap::new(),
                by_file: HashMap::new(),
                open_files: HashMap::new(),
                claims: claims::Claims::new(&home),
                parent_close: HashMap::new(),
            })),
            notices,
        };
        hosted.load();
        hosted
    }

    pub fn watcher_ids(&self, child_id: &str) -> Vec<u64> {
        self.inner
            .lock()
            .unwrap()
            .agents
            .get(child_id)
            .map(|a| a.watchers.iter().copied().collect())
            .unwrap_or_default()
    }

    /// Parent sessions with a child process that is still alive.
    pub fn live_parents(&self) -> HashSet<String> {
        self.inner
            .lock()
            .unwrap()
            .agents
            .values()
            .filter(|a| a.is_live())
            .map(|a| a.parent_session.clone())
            .collect()
    }

    /// The ids of the children held as alive, sorted.
    pub fn live_ids(&self) -> Vec<String> {
        let g = self.inner.lock().unwrap();
        let mut ids: Vec<String> = g
            .agents
            .values()
            .filter(|a| a.is_live())
            .map(|a| a.child_id.clone())
            .collect();
        ids.sort();
        ids
    }

    #[cfg(test)]
    pub(crate) fn set_pid_for_test(&self, child_id: &str, pid: u32) {
        if let Some(a) = self.inner.lock().unwrap().agents.get_mut(child_id) {
            a.pid = pid;
            a.unexited = pid != 0;
        }
    }

    /// The children with a warm residency.
    #[cfg(test)]
    pub(crate) fn all_warm_for_test(&self) -> Vec<String> {
        let g = self.inner.lock().unwrap();
        g.agents
            .values()
            .filter(|a| a.residency == "warm")
            .map(|a| a.child_id.clone())
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn insert_warm_for_test(&self, child_id: &str, parent: &str) {
        let mut agent = Agent::new(
            child_id,
            parent,
            "run",
            "name",
            "token",
            Vec::new(),
            ".".into(),
        );
        agent.residency = "warm".into();
        self.inner
            .lock()
            .unwrap()
            .agents
            .insert(child_id.into(), agent);
    }

    /// The children that keep the daemon from idling out: the warm ones, and
    /// those parked with a process still starting or in a turn.
    pub fn warm_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap()
            .agents
            .values()
            .filter(|a| a.is_at_work())
            .count()
    }

    /// Drop up to [`RECLAIM_BATCH`] control records, from memory and then from
    /// disk under the same hold, so nothing can bring one back in between:
    /// those parked for `retention_ms`, else the oldest over the caps. A child
    /// with a process, or in a user's pi, is never chosen. A record that
    /// could not be read is not in memory and so stays. Conversation files
    /// are not touched. Returns the child ids; empty when nothing is left to
    /// drop.
    pub fn reclaim_records(&self, retention_ms: Option<u64>) -> Vec<String> {
        let mut g = self.inner.lock().unwrap();
        let now = now_ms();
        let mut chosen: Vec<String> = retention_ms.map_or_else(Vec::new, |retention| {
            g.agents
                .values()
                .filter(|a| a.is_reclaimable())
                .filter(|a| {
                    a.idle_since
                        .is_some_and(|at| now.saturating_sub(at) >= retention)
                })
                .map(|a| a.child_id.clone())
                .collect()
        });
        if chosen.is_empty() {
            chosen = over_record_caps(&g);
        }
        chosen.truncate(RECLAIM_BATCH);
        let dir = g.home.join("agents");
        let prompts = dir.join("prompts");
        for id in &chosen {
            let Some(agent) = g.agents.remove(id) else {
                continue;
            };
            if let Some(file) = agent.session_file {
                if g.by_file.get(&file) == Some(id) {
                    g.by_file.remove(&file);
                }
            }
            // A failure leaves the record for the next start to load.
            let _ = std::fs::remove_file(dir.join(format!("{id}.json")));
            let prompt = prompts.join(format!("{id}.md"));
            if !crate::gc::is_link(&prompts) && crate::gc::prompt_is_old(&prompt) {
                let _ = std::fs::remove_file(prompt);
            }
        }
        chosen
    }

    /// Remove the prompt of `child_id` if it is old and no record, in memory
    /// or on disk, goes with it: left by a spawn that failed, or by a record
    /// that was reclaimed while the prompt was still new.
    pub fn remove_orphan_prompt(&self, child_id: &str) {
        let g = self.inner.lock().unwrap();
        let dir = g.home.join("agents");
        let prompt = dir.join("prompts").join(format!("{child_id}.md"));
        if !g.agents.contains_key(child_id)
            && !dir.join(format!("{child_id}.json")).exists()
            && !crate::gc::is_link(&dir.join("prompts"))
            && crate::gc::prompt_is_old(&prompt)
        {
            let _ = std::fs::remove_file(prompt);
        }
    }

    pub fn auth_child(&self, child_id: &str, token: &str) -> Result<String, ProtoError> {
        let g = self.inner.lock().unwrap();
        let agent = g
            .agents
            .get(child_id)
            .ok_or_else(|| ProtoError::new(E_NOT_FOUND, "unknown child"))?;
        if agent.token != token {
            return Err(ProtoError::new(E_FORBIDDEN, "bad child token"));
        }
        Ok(agent.parent_session.clone())
    }

    pub fn set_child_conn(&self, child_id: &str, conn_id: Option<u64>) {
        if let Some(agent) = self.inner.lock().unwrap().agents.get_mut(child_id) {
            agent.child_conn = conn_id;
        }
    }

    pub fn child_of_conn(&self, child_id: &str) -> Option<u64> {
        self.inner
            .lock()
            .unwrap()
            .agents
            .get(child_id)
            .and_then(|a| a.child_conn)
    }

    /// Parent extensions may touch only their own children. A hosted child may
    /// touch itself, and siblings in the same run only when `sibling_input` is
    /// set (send/watch). Park, takeover and UI replies stay with the owner.
    /// The CLI (top, attach) may touch any child.
    pub fn authorize(
        &self,
        role: &str,
        session_id: Option<&str>,
        caller_child: Option<&str>,
        target: &str,
        sibling_input: bool,
    ) -> Result<(), ProtoError> {
        let g = self.inner.lock().unwrap();
        let agent = g
            .agents
            .get(target)
            .ok_or_else(|| ProtoError::new(E_NOT_FOUND, "unknown child"))?;
        match role {
            "cli" => Ok(()),
            "child" => {
                let me = caller_child.unwrap_or("");
                if me == target {
                    return Ok(());
                }
                if !sibling_input {
                    return Err(ProtoError::new(
                        E_FORBIDDEN,
                        "a hosted child cannot address that agent",
                    ));
                }
                match g.agents.get(me) {
                    Some(mine)
                        if mine.parent_session == agent.parent_session
                            && mine.run_id == agent.run_id =>
                    {
                        Ok(())
                    }
                    _ => Err(ProtoError::new(
                        E_FORBIDDEN,
                        "a hosted child cannot address that agent",
                    )),
                }
            }
            _ => {
                if session_id == Some(agent.parent_session.as_str()) {
                    Ok(())
                } else {
                    Err(ProtoError::new(
                        E_FORBIDDEN,
                        "that subagent belongs to another session",
                    ))
                }
            }
        }
    }

    pub fn lookup(
        &self,
        session_id: Option<&str>,
        session_file: Option<&str>,
    ) -> Option<crate::proto::HostedNotice> {
        let g = self.inner.lock().unwrap();
        let id = resolve_id(&g, session_id, session_file)?;
        g.agents.get(&id).map(|a| a.notice())
    }

    /// Parent session that owns this hosted child.
    pub fn parent_of(&self, child_id: &str) -> Option<String> {
        self.inner
            .lock()
            .unwrap()
            .agents
            .get(child_id)
            .map(|a| a.parent_session.clone())
    }

    /// Same-run siblings, including the caller. A hosted child uses this to address peers.
    pub fn peers(&self, child_id: &str) -> Vec<Value> {
        let g = self.inner.lock().unwrap();
        let Some(me) = g.agents.get(child_id) else {
            return Vec::new();
        };
        let parent = me.parent_session.clone();
        let run = me.run_id.clone();
        g.agents
            .values()
            .filter(|a| a.parent_session == parent && a.run_id == run)
            .map(|a| {
                json!({
                    "child_id": a.child_id,
                    "name": a.name,
                    "run_id": a.run_id,
                    "activity": a.activity,
                    "residency": a.residency,
                })
            })
            .collect()
    }

    pub fn set_pi_version(&self, child_id: &str, version: &str) {
        if version.is_empty() {
            return;
        }
        let home = {
            let mut g = self.inner.lock().unwrap();
            if let Some(agent) = g.agents.get_mut(child_id) {
                agent.pi_version = Some(version.to_string());
            }
            g.home.clone()
        };
        if let Some(agent) = self.inner.lock().unwrap().agents.get(child_id) {
            agent.persist(&home);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn spawn(
        &self,
        parent_session: &str,
        child_id: &str,
        run_id: &str,
        name: &str,
        argv: Vec<String>,
        cwd: String,
        env: HashMap<String, String>,
        session_file: Option<String>,
        conversation: Conversation,
    ) -> Result<Value, ProtoError> {
        let asked = Asked {
            session_file: session_file.filter(|f| !f.is_empty()),
            conversation,
            requested: true,
        };
        self.start(
            parent_session,
            child_id,
            run_id,
            name,
            argv,
            cwd,
            env,
            asked,
        )
        .await
        .map(|(child, _)| child)
    }

    /// As [`Hosted::spawn`], with the number of the process that was started,
    /// or was already running. The only way a child's process is started.
    #[allow(clippy::too_many_arguments)]
    async fn start(
        &self,
        parent_session: &str,
        child_id: &str,
        run_id: &str,
        name: &str,
        argv: Vec<String>,
        cwd: String,
        mut env: HashMap<String, String>,
        asked: Asked,
    ) -> Result<(Value, u64), ProtoError> {
        let Asked {
            session_file,
            conversation,
            requested,
        } = asked;
        if argv.is_empty() || argv.iter().any(|a| a.is_empty()) {
            return Err(ProtoError::new(E_BAD_REQUEST, "agent argv is empty"));
        }
        let token = fresh_token();
        env.insert("PI_FAMULUS_CHILD_ID".into(), child_id.to_string());
        env.insert("PI_FAMULUS_CHILD_TOKEN".into(), token.clone());
        let (stdin_tx, stdin_rx) = mpsc::unbounded_channel::<String>();
        let home = self.inner.lock().unwrap().home.clone();
        let archive = session_files::archive_dir(&home);
        // The file a wait for the previous process holds.
        let mut held: Option<String> = None;
        let mut waiting = false;
        let (process, start_argv, known, recorded, claimed) = loop {
            // Listed outside the lock: the archive grows without bound.
            let archived = start::archived(&archive, child_id);
            // One hold of the lock from the checks to the occupying of the
            // child's process: two starts cannot both pass.
            let (previous, pid) = {
                let mut g = self.inner.lock().unwrap();
                // What was held over the wait is taken again below, or let go
                // with a refusal.
                if std::mem::take(&mut waiting) {
                    if let Some(agent) = g.agents.get_mut(child_id) {
                        agent.stop_awaiting(held.as_deref());
                    }
                }
                if let Some(agent) = g.agents.get(child_id) {
                    if agent.parent_session_claimed_externally() {
                        return Err(ProtoError::new(
                            E_FORBIDDEN,
                            format!(
                                "{child_id} is open in pi session {}; ask the user or wait",
                                agent.parent_session
                            ),
                        ));
                    }
                    if agent.run_id != run_id {
                        return Err(ProtoError::new(
                            E_FORBIDDEN,
                            format!("child {child_id} belongs to another run"),
                        ));
                    }
                }
                // With the field, a request names one conversation only,
                // running or not.
                if requested && conversation != Conversation::Unsaid {
                    start::one_conversation(
                        &cwd,
                        &archive,
                        session_file.as_deref(),
                        session_files::session_flag(&argv),
                    )?;
                }
                if let Some(agent) = g.agents.get(child_id) {
                    if agent.residency == "warm" {
                        if agent.parent_session != parent_session {
                            return Err(ProtoError::new(
                                E_FORBIDDEN,
                                format!(
                                    "child {child_id} is hosted for session {}",
                                    agent.parent_session
                                ),
                            ));
                        }
                        agent.admits(conversation, &archive, &archived)?;
                        return Ok((agent.public_json(), agent.process));
                    }
                }
                let recorded = g.agents.get(child_id).and_then(|a| a.session_file.clone());
                let named = session_files::session_flag(&argv);
                // Before anything is chosen or dropped.
                session_files::refuse_if_open(
                    &g,
                    child_id,
                    &cwd,
                    &[recorded.as_deref(), session_file.as_deref(), named],
                )?;
                // What is to be opened; `None`: left to the arguments, or a
                // new conversation.
                let open = match conversation {
                    Conversation::Unsaid => None,
                    _ => start::choose(
                        conversation,
                        &start::Names {
                            cwd: &cwd,
                            archive: &archive,
                            recorded: recorded.as_deref(),
                            named: session_file.as_deref(),
                            argv_named: named,
                            requested,
                        },
                        &archived,
                    )?,
                };
                let in_use = open
                    .as_deref()
                    .or(named)
                    .map(|file| Path::new(&cwd).join(file).to_string_lossy().into_owned());
                let previous = g.agents.get(child_id).filter(|a| a.unexited);
                match previous.map(|a| (a.process, a.pid)) {
                    Some(previous) => {
                        held = in_use;
                        if let Some(agent) = g.agents.get_mut(child_id) {
                            agent.awaited.extend(held.clone());
                            waiting = true;
                        }
                        previous
                    }
                    None => {
                        let record = home.join("agents").join(format!("{child_id}.json"));
                        let known = g.agents.contains_key(child_id) || record.exists();
                        let claimed = g.claims.files.clone();
                        let (start_argv, converses) = match (conversation, &open) {
                            (Conversation::Unsaid, _) => (
                                argv.clone(),
                                start::starts_on_content(
                                    &cwd,
                                    &argv,
                                    recorded.as_deref(),
                                    &archived,
                                ),
                            ),
                            (_, Some(file)) => (
                                session_files::with_session_flags(&argv, &["--session", file]),
                                true,
                            ),
                            (_, None) => {
                                let dir = archive.to_string_lossy();
                                let flags = ["--session-dir", &dir, "--session-id", child_id];
                                // A name that holds nothing is not kept by
                                // what is started instead.
                                if let Some(lost) = g
                                    .agents
                                    .get_mut(child_id)
                                    .and_then(|a| a.session_file.take())
                                {
                                    g.by_file.remove(&lost);
                                }
                                (session_files::with_session_flags(&argv, &flags), false)
                            }
                        };
                        env.insert("PI_FAMULUS_HOME".into(), g.home.display().to_string());
                        let process = NEXT_PROCESS.fetch_add(1, Ordering::Relaxed);
                        let agent = g.agents.entry(child_id.to_string()).or_insert_with(|| {
                            Agent::new(
                                child_id,
                                parent_session,
                                run_id,
                                name,
                                &token,
                                start_argv.clone(),
                                cwd.clone(),
                            )
                        });
                        agent.parent_session = parent_session.to_string();
                        agent.run_id = run_id.to_string();
                        agent.name = name.to_string();
                        agent.token = token;
                        agent.argv = start_argv.clone();
                        agent.cwd = cwd.clone();
                        agent.env = env.clone();
                        agent.residency = "warm".into();
                        agent.activity = "starting".into();
                        agent.retired_conns.extend(agent.child_conn.take());
                        agent.process = process;
                        agent.process_since = now_ms();
                        agent.unexited = true;
                        agent.converses = converses;
                        agent.unanswered.clear();
                        agent.stderr.clear();
                        agent.stdin = Some(stdin_tx);
                        agent.park_scheduled = false;
                        agent.idle_since = None;
                        agent.starting = true;
                        agent.pinned = open
                            .clone()
                            .or_else(|| session_files::session_flag(&argv).map(str::to_string));
                        break (process, start_argv, known, recorded, claimed);
                    }
                }
            };
            // deferred: letting go of the awaited file when the request is dropped during this wait | impact: it stays marked as awaited, so the child's record is not reclaimed and the file not cleaned until the daemon restarts | trigger: a report of records or files never reclaimed in a long-lived daemon
            if let Err(e) = self.end_previous(child_id, previous, pid).await {
                if waiting {
                    let mut g = self.inner.lock().unwrap();
                    if let Some(agent) = g.agents.get_mut(child_id) {
                        agent.stop_awaiting(held.as_deref());
                    }
                }
                return Err(e);
            }
        };
        // For a caller that states nothing, as before the field: looked up
        // now that the child is marked as starting, so that nothing moves its
        // file away between the look and the start.
        let recorded = recorded.as_deref();
        let argv = if conversation == Conversation::Unsaid
            && session_files::keeps_in_archive(&home, &claimed, child_id, &cwd, recorded, known)
        {
            session_files::with_session_dir(start_argv, &archive)
        } else {
            start_argv
        };
        if let Some(agent) = self.inner.lock().unwrap().agents.get_mut(child_id) {
            agent.argv = argv.clone();
        }
        let proc = spawn_rpc(&argv, &cwd, &env).await.map_err(|e| {
            self.mark_failed(child_id, process, &e.to_string());
            if let Some(agent) = self.inner.lock().unwrap().agents.get_mut(child_id) {
                agent.unexited &= agent.process != process;
                agent.winding_down &= agent.process != process;
            }
            ProtoError::new(crate::proto::E_INTERNAL, format!("spawn failed: {e}"))
        })?;
        let pid = proc.pid;
        {
            let mut g = self.inner.lock().unwrap();
            if let Some(agent) = g.agents.get_mut(child_id).filter(|a| a.process == process) {
                agent.pid = pid;
            }
        }
        let end = self.pump(
            child_id.to_string(),
            process,
            proc.stdout,
            proc.stderr,
            proc.stdin,
            stdin_rx,
            proc.child,
        );
        if let Some(agent) = self.inner.lock().unwrap().agents.get_mut(child_id) {
            if agent.process == process {
                agent.end = Some(end);
            }
        }
        let _handshake = Handshake {
            hosted: self,
            child_id,
            process,
        };
        let state = match self
            .rpc_ready(
                child_id,
                "get_state",
                "",
                "daemon",
                None,
                (process, Conversation::Unsaid),
            )
            .await
        {
            Ok(v) => v,
            Err(e) => {
                self.mark_failed(child_id, process, &e.message);
                // The process started here, whatever the child has become.
                self.end_process(child_id, process);
                return Err(e);
            }
        };
        {
            let mut g = self.inner.lock().unwrap();
            let home = g.home.clone();
            let g = &mut *g;
            // Only if the child has not had another process since.
            if let Some(agent) = g.agents.get_mut(child_id).filter(|a| a.process == process) {
                if let Some(file) = state.get("sessionFile").and_then(|v| v.as_str()) {
                    if let Some(old) = agent.session_file.replace(file.to_string()) {
                        g.by_file.remove(&old);
                    }
                    g.by_file.insert(file.to_string(), child_id.to_string());
                    agent.persist(&home);
                }
                if let Some(id) = state.get("sessionId").and_then(|v| v.as_str()) {
                    agent.pi_session_id = Some(id.to_string());
                }
                let streaming = state
                    .get("isStreaming")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                // Parked while starting, with no turn to finish.
                agent.winding_down &= streaming;
                if agent.activity == "starting" {
                    if streaming {
                        agent.activity = "running".into();
                    } else {
                        agent.activity = "idle".into();
                        agent.idle_since = Some(now_ms());
                    }
                }
                agent.starting = false;
                agent.pinned = None;
            }
        }
        self.emit_state(child_id);
        let g = self.inner.lock().unwrap();
        g.agents
            .get(child_id)
            .map(|a| (a.public_json(), process))
            .ok_or_else(|| ProtoError::new(E_NOT_FOUND, "child vanished"))
    }

    /// Before a child's next process is started: wait, not under the lock,
    /// for `process` to exit and have its output read, ending its group by
    /// the pid it was spawned with if it takes more than 5 s.
    async fn end_previous(&self, child_id: &str, process: u64, pid: u32) -> Result<(), ProtoError> {
        wait_pid_gone(pid).await;
        // What it left is read a moment after it has gone.
        let deadline = tokio::time::Instant::now() + OUTPUT_DRAIN + Duration::from_secs(1);
        while self
            .inner
            .lock()
            .unwrap()
            .agents
            .get(child_id)
            .is_some_and(|a| a.process == process && a.unexited)
        {
            if tokio::time::Instant::now() >= deadline {
                return Err(ProtoError::new(
                    crate::proto::E_INTERNAL,
                    format!(
                        "the previous process of {child_id} has not exited; nothing was started"
                    ),
                ));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    }

    /// End every child's process, before an in-place upgrade: the new image
    /// would know nothing of them. Returns the children that had one, once
    /// every exit has been taken; not while one cannot be ended.
    pub(crate) async fn end_all(&self) -> Vec<String> {
        let live: Vec<(String, u64)> = {
            let g = self.inner.lock().unwrap();
            g.agents
                .values()
                .filter(|a| a.unexited)
                .map(|a| (a.child_id.clone(), a.process))
                .collect()
        };
        for (id, _) in &live {
            let _ = self.park_inner(id, "upgrade");
        }
        if tokio::time::timeout(UPGRADE_EXIT_GRACE, self.exited(&live))
            .await
            .is_err()
        {
            for (id, process) in &live {
                self.end_process(id, *process);
            }
            self.exited(&live).await;
        }
        live.into_iter().map(|(id, _)| id).collect()
    }

    /// Wait until the exit of each of `processes` has been taken.
    async fn exited(&self, processes: &[(String, u64)]) {
        let running = |(id, process): &(String, u64)| {
            let g = self.inner.lock().unwrap();
            g.agents
                .get(id)
                .is_some_and(|a| a.process == *process && a.unexited)
        };
        while processes.iter().any(running) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub async fn rpc(
        &self,
        child_id: &str,
        op: &str,
        text: &str,
        source: &str,
        since: Option<&str>,
        conversation: Conversation,
    ) -> Result<Value, ProtoError> {
        if source.starts_with("ch_") && source != child_id && !self.same_run(source, child_id) {
            return Err(ProtoError::new(
                E_FORBIDDEN,
                "cross-run messaging not allowed",
            ));
        }
        // What adds nothing to the conversation assumes nothing of it.
        let conversation = if adds_to_conversation(op) {
            conversation
        } else {
            Conversation::Unsaid
        };
        let process = self.ensure_warm(child_id, conversation).await?;
        self.rpc_ready(child_id, op, text, source, since, (process, conversation))
            .await
    }

    async fn rpc_ready(
        &self,
        child_id: &str,
        op: &str,
        text: &str,
        source: &str,
        since: Option<&str>,
        // The process found or made ready for this request, and what the
        // request assumes of its conversation.
        (process, conversation): (u64, Conversation),
    ) -> Result<Value, ProtoError> {
        let id = format!("in_{}", fresh_token());
        let line = rpc_line(&id, op, text, since);
        let (tx, rx) = oneshot::channel();
        let archive = session_files::archive_dir(&self.inner.lock().unwrap().home);
        // Read only where it is asked: a whole directory.
        let archived = match conversation {
            Conversation::Fresh => start::archived(&archive, child_id),
            _ => Ok(Vec::new()),
        };
        {
            let mut g = self.inner.lock().unwrap();
            let agent = g
                .agents
                .get_mut(child_id)
                .ok_or_else(|| ProtoError::new(E_NOT_FOUND, "unknown child"))?;
            // Under the hold that sends: the child may have been parked and
            // started again. What was meant for one process is never put to
            // another.
            if agent.process != process {
                return Err(ProtoError::new(
                    crate::proto::E_INTERNAL,
                    "the child was restarted while the request was on its way; nothing was sent",
                ));
            }
            // Again under the hold that sends: another input may have gone,
            // or a turn begun, since the process was made ready.
            agent.admits(conversation, &archive, &archived)?;
            let stdin = agent
                .stdin
                .clone()
                .ok_or_else(|| ProtoError::new(crate::proto::E_INTERNAL, "child has no stdin"))?;
            agent.pending.insert(id.clone(), tx);
            stdin
                .send(line)
                .map_err(|_| ProtoError::new(crate::proto::E_INTERNAL, "child stdin closed"))?;
            if adds_to_conversation(op) && !agent.converses {
                agent.unanswered.insert(id.clone());
            }
            // A look at a child, or an abort, attaches nobody and leaves its
            // idle clock. A prompt restarts the clock, which runs until a
            // turn starts, and attaches the user once pi accepts it.
            if source == "user" && adds_to_conversation(op) {
                agent.user_input.insert(id);
                if !matches!(agent.activity.as_str(), "running" | "starting") {
                    agent.idle_since = Some(now_ms());
                }
            }
        }
        match tokio::time::timeout(HANDSHAKE_TIMEOUT, rx).await {
            Ok(Ok(v)) => {
                if v.get("success").and_then(|s| s.as_bool()) == Some(false) {
                    let msg = v
                        .get("error")
                        .and_then(|e| e.as_str())
                        .unwrap_or("rpc command failed");
                    return Err(ProtoError::new(E_BAD_REQUEST, msg));
                }
                let mut data = v.get("data").cloned().unwrap_or(json!({}));
                let driver = self
                    .inner
                    .lock()
                    .unwrap()
                    .agents
                    .get(child_id)
                    .map(|a| a.driver.clone());
                if let (Some(obj), Some(driver)) = (data.as_object_mut(), driver) {
                    obj.insert("driver".into(), json!(driver));
                }
                Ok(data)
            }
            _ => Err(ProtoError::new(
                crate::proto::E_INTERNAL,
                "hosted pi did not answer",
            )),
        }
    }

    pub fn watch(&self, child_id: &str, conn_id: u64) -> Result<(), ProtoError> {
        let mut g = self.inner.lock().unwrap();
        let agent = g
            .agents
            .get_mut(child_id)
            .ok_or_else(|| ProtoError::new(E_NOT_FOUND, "unknown child"))?;
        agent.watchers.insert(conn_id);
        Ok(())
    }

    pub fn unwatch(&self, child_id: &str, conn_id: u64) {
        if let Some(agent) = self.inner.lock().unwrap().agents.get_mut(child_id) {
            agent.watchers.remove(&conn_id);
        }
    }

    pub fn drop_conn(&self, conn_id: u64) {
        let mut g = self.inner.lock().unwrap();
        let released = session_files::release(&mut g, conn_id);
        for agent in g.agents.values_mut() {
            agent.watchers.remove(&conn_id);
            if agent.child_conn == Some(conn_id) {
                agent.child_conn = None;
            }
        }
        drop(g);
        for id in released {
            self.emit_state(&id);
        }
    }

    pub async fn comms(
        &self,
        child_id: &str,
        request_id: &str,
        reason: &str,
        message: &str,
    ) -> Result<String, ProtoError> {
        let (parent, name, child_conn) = {
            let g = self.inner.lock().unwrap();
            let agent = g
                .agents
                .get(child_id)
                .ok_or_else(|| ProtoError::new(E_NOT_FOUND, "unknown child"))?;
            (
                agent.parent_session.clone(),
                agent.name.clone(),
                agent.child_conn,
            )
        };
        if reason != "need_decision" {
            self.send_notice(Notice {
                parent_session: parent,
                child_id: child_id.to_string(),
                event: EventKind::AgentCommsEvent {
                    child_id: child_id.to_string(),
                    request_id: request_id.to_string(),
                    reason: reason.to_string(),
                    message: message.to_string(),
                    name,
                },
                process: None,
            });
            return Ok("ok".into());
        }
        let (tx, rx) = oneshot::channel();
        self.inner
            .lock()
            .unwrap()
            .agents
            .get_mut(child_id)
            .map(|a| a.comms.insert(request_id.to_string(), tx));
        self.send_notice(Notice {
            parent_session: parent,
            child_id: child_id.to_string(),
            event: EventKind::AgentCommsEvent {
                child_id: child_id.to_string(),
                request_id: request_id.to_string(),
                reason: reason.to_string(),
                message: message.to_string(),
                name,
            },
            process: None,
        });
        let _ = child_conn;
        match tokio::time::timeout(DECISION_TIMEOUT, rx).await {
            Ok(Ok(reply)) => Ok(reply),
            _ => Ok(
                "Supervisor did not respond within 10 minutes; decide yourself and continue."
                    .into(),
            ),
        }
    }

    pub fn comms_reply(
        &self,
        request_id: &str,
        child_id: &str,
        message: &str,
    ) -> Result<(), ProtoError> {
        let mut g = self.inner.lock().unwrap();
        if let Some(agent) = g.agents.get_mut(child_id) {
            if let Some(tx) = agent.comms.remove(request_id) {
                let _ = tx.send(message.to_string());
                return Ok(());
            }
        }
        Err(ProtoError::new(
            E_NOT_FOUND,
            "no pending decision with that request_id",
        ))
    }

    pub fn cache(
        &self,
        child_id: &str,
        expires_at: Option<u64>,
        tier: Option<String>,
        lifetime_ms: Option<u64>,
    ) {
        let home = {
            let mut g = self.inner.lock().unwrap();
            if let Some(agent) = g.agents.get_mut(child_id) {
                agent.cache_expires_at = expires_at;
                agent.cache_tier = tier;
                agent.cache_lifetime_ms = lifetime_ms;
            }
            g.home.clone()
        };
        if let Some(agent) = self.inner.lock().unwrap().agents.get(child_id) {
            agent.persist(&home);
        }
        self.emit_state(child_id);
    }

    pub fn ui_response(
        &self,
        child_id: &str,
        rpc_id: &str,
        value: &Value,
        cancelled: bool,
    ) -> Result<(), ProtoError> {
        let line = if cancelled {
            json!({"type":"extension_ui_response","id": rpc_id, "cancelled": true}).to_string()
        } else {
            let mut body = json!({"type":"extension_ui_response","id": rpc_id});
            if let Some(obj) = body.as_object_mut() {
                if let Some(map) = value.as_object() {
                    for (k, v) in map {
                        obj.insert(k.clone(), v.clone());
                    }
                } else {
                    obj.insert("value".into(), value.clone());
                }
            }
            body.to_string()
        };
        let g = self.inner.lock().unwrap();
        let agent = g
            .agents
            .get(child_id)
            .ok_or_else(|| ProtoError::new(E_NOT_FOUND, "unknown child"))?;
        let stdin = agent
            .stdin
            .clone()
            .ok_or_else(|| ProtoError::new(crate::proto::E_INTERNAL, "child is not warm"))?;
        stdin
            .send(line)
            .map_err(|_| ProtoError::new(crate::proto::E_INTERNAL, "child stdin closed"))?;
        Ok(())
    }

    pub fn park(&self, child_id: &str, reason: &str) -> Result<(), ProtoError> {
        self.park_inner(child_id, reason)
    }

    /// Abort the hosted process and wait until it has left the session file.
    pub async fn takeover(&self, child_id: &str) -> Result<(), ProtoError> {
        let (pid, process) = {
            let g = self.inner.lock().unwrap();
            let agent = g
                .agents
                .get(child_id)
                .ok_or_else(|| ProtoError::new(E_NOT_FOUND, "unknown child"))?;
            (agent.pid, agent.process)
        };
        if pid != 0 {
            self.rpc_nowait(child_id, process, "abort");
        }
        self.park_inner(child_id, "takeover")?;
        wait_pid_gone(pid).await;
        Ok(())
    }

    pub fn on_parent_closed(&self, parent_session: &str) {
        let ids: Vec<(String, u64)> = {
            let g = self.inner.lock().unwrap();
            g.agents
                .iter()
                .filter(|(_, a)| a.parent_session == parent_session && a.activity == "running")
                .map(|(id, a)| (id.clone(), a.process))
                .collect()
        };
        for (id, process) in ids {
            self.rpc_nowait(&id, process, "abort");
        }
    }

    /// Remember when this parent session's running children should be aborted
    /// if it has not reconnected. `deadline_ms` is on the daemon clock.
    pub fn schedule_parent_close(&self, parent_session: &str, deadline_ms: u64) {
        let mut g = self.inner.lock().unwrap();
        g.parent_close
            .entry(parent_session.to_string())
            .or_insert(deadline_ms);
    }

    /// Same-session Hello: the parent came back before the abort was due.
    pub fn cancel_parent_close(&self, parent_session: &str) {
        self.inner
            .lock()
            .unwrap()
            .parent_close
            .remove(parent_session);
    }

    pub fn tick(&self, now: u64) -> Vec<String> {
        let limits = limits_of(&self.inner.lock().unwrap().home);
        let mut park = Vec::new();
        let mut detach = Vec::new();
        {
            let g = self.inner.lock().unwrap();
            let warm_idle: Vec<(String, u64)> = g
                .agents
                .values()
                .filter(|a| {
                    a.residency == "warm" && a.activity != "running" && a.activity != "starting"
                })
                .map(|a| (a.child_id.clone(), a.idle_since.unwrap_or(now)))
                .collect();
            let mut idle_ids: Vec<String> = warm_idle.iter().map(|(id, _)| id.clone()).collect();
            if warm_idle.len() > limits.max_warm {
                idle_ids.sort_by_key(|id| {
                    warm_idle
                        .iter()
                        .find(|(i, _)| i == id)
                        .map(|(_, t)| *t)
                        .unwrap_or(0)
                });
                let extra = warm_idle.len().saturating_sub(limits.max_warm);
                park.extend(
                    idle_ids
                        .iter()
                        .take(extra)
                        .cloned()
                        .map(|id| (id, "warm-cap")),
                );
            }
            for agent in g.agents.values() {
                if agent.residency != "warm"
                    || agent.activity == "running"
                    || agent.activity == "starting"
                {
                    continue;
                }
                let idle = agent.idle_since.unwrap_or(now);
                let due = park_due_at(idle, agent.cache_expires_at, &limits);
                if now >= due {
                    park.push((agent.child_id.clone(), "retention"));
                }
                if agent.driver == "user" {
                    if let Some(at) = agent.last_user_ms {
                        if now.saturating_sub(at) >= USER_DRIVER_MS {
                            detach.push(agent.child_id.clone());
                        }
                    }
                }
            }
        }
        // A parked process that does not exit on its closed stdin is ended.
        let mut stuck = Vec::new();
        for agent in self.inner.lock().unwrap().agents.values_mut() {
            if agent.unexited
                && agent.residency == "parked"
                && now >= *agent.end_due.get_or_insert(now + PARK_EXIT_MS)
            {
                stuck.push((agent.child_id.clone(), agent.process));
            }
        }
        for (id, process) in stuck {
            self.end_process(&id, process);
        }
        for (id, reason) in park {
            let _ = self.park_inner(&id, reason);
        }
        for id in detach {
            self.release_driver(&id);
        }
        let mut due = Vec::new();
        {
            let mut g = self.inner.lock().unwrap();
            g.parent_close.retain(|sid, deadline| {
                if now >= *deadline {
                    due.push(sid.clone());
                    false
                } else {
                    true
                }
            });
        }
        due
    }

    fn ensure_warm(
        &self,
        child_id: &str,
        conversation: Conversation,
    ) -> impl std::future::Future<Output = Result<u64, ProtoError>> + '_ {
        let child_id = child_id.to_string();
        async move {
            let snapshot = {
                let g = self.inner.lock().unwrap();
                let agent = g
                    .agents
                    .get(&child_id)
                    .ok_or_else(|| ProtoError::new(E_NOT_FOUND, "unknown child"))?;
                if agent.residency == "warm" && agent.stdin.is_some() {
                    return Ok(agent.process);
                }
                if agent.residency == "parked" && agent.parent_session_claimed_externally() {
                    return Err(ProtoError::new(
                        E_FORBIDDEN,
                        format!(
                            "{child_id} is open in pi session {}; ask the user or wait",
                            agent.parent_session
                        ),
                    ));
                }
                (
                    agent.argv.clone(),
                    agent.cwd.clone(),
                    agent.env.clone(),
                    agent.run_id.clone(),
                    agent.name.clone(),
                    agent.parent_session.clone(),
                )
            };
            let (argv, cwd, env, run_id, name, parent) = snapshot;
            // The names in what is kept are not this request's.
            let asked = Asked {
                session_file: None,
                conversation,
                requested: false,
            };
            self.start(&parent, &child_id, &run_id, &name, argv, cwd, env, asked)
                .await
                .map(|(_, process)| process)
        }
    }

    fn park_inner(&self, child_id: &str, reason: &str) -> Result<(), ProtoError> {
        let (parent, name) = {
            let mut g = self.inner.lock().unwrap();
            let home = g.home.clone();
            let agent = g
                .agents
                .get_mut(child_id)
                .ok_or_else(|| ProtoError::new(E_NOT_FOUND, "unknown child"))?;
            agent.park_scheduled = true;
            agent.stdin.take();
            if agent.residency != "parked" {
                agent.idle_since = Some(now_ms());
            }
            agent.residency = "parked".into();
            if agent.activity == "running" || agent.activity == "starting" {
                agent.activity = "idle".into();
                agent.winding_down = agent.unexited;
            }
            // A user's pi that has the child keeps it.
            if agent.claimers.is_empty() {
                agent.driver = "parent".into();
            }
            agent.persist(&home);
            (agent.parent_session.clone(), agent.name.clone())
        };
        self.emit_state(child_id);
        let home = self.inner.lock().unwrap().home.clone();
        crate::events::emit(
            &home,
            Some(&parent),
            "agent.park",
            Some(child_id),
            json!({ "reason": reason, "name": name }),
        );
        Ok(())
    }

    fn release_driver(&self, child_id: &str) {
        let notice = {
            let mut g = self.inner.lock().unwrap();
            let Some(agent) = g.agents.get_mut(child_id) else {
                return;
            };
            if agent.driver != "user" {
                return;
            }
            agent.driver = "parent".into();
            let spoke = agent.user_spoke;
            agent.user_spoke = false;
            spoke.then(|| {
                (
                    agent.parent_session.clone(),
                    agent.name.clone(),
                    agent.last_text.clone(),
                )
            })
        };
        self.emit_state(child_id);
        if let Some((parent, name, last_text)) = notice {
            self.send_notice(Notice {
                parent_session: parent,
                child_id: child_id.to_string(),
                event: EventKind::AgentDetach {
                    child_id: child_id.to_string(),
                    name,
                    last_text,
                },
                process: None,
            });
        }
    }

    fn rpc_nowait(&self, child_id: &str, process: u64, op: &str) {
        let id = format!("in_{}", fresh_token());
        let line = rpc_line(&id, op, "", None);
        if let Some(agent) = self.inner.lock().unwrap().agents.get(child_id) {
            if let Some(stdin) = agent.stdin.as_ref().filter(|_| agent.process == process) {
                let _ = stdin.send(line);
            }
        }
    }

    /// The start of `process` failed. A child that has since been parked or
    /// claimed, or has another process, keeps what it says.
    fn mark_failed(&self, child_id: &str, process: u64, error: &str) {
        let mut g = self.inner.lock().unwrap();
        let Some(agent) = g.agents.get_mut(child_id).filter(|a| a.process == process) else {
            return;
        };
        // The start is over either way, and lets go of its file.
        agent.starting = false;
        agent.pinned = None;
        if !agent.park_scheduled && agent.driver != "external" {
            agent.activity = "failed".into();
            agent.residency = "none".into();
            agent.last_settle = Some("failed".into());
            agent.idle_since = Some(now_ms());
            agent.stderr = error.to_string();
            agent.stdin.take();
        }
    }

    fn emit_state(&self, child_id: &str) {
        let g = self.inner.lock().unwrap();
        if let Some(agent) = g.agents.get(child_id) {
            let notice = agent.state_notice();
            drop(g);
            self.send_notice(notice);
        }
    }

    /// When the process that replaced the one `notice` tells of was started.
    /// `None`: the notice is still the child's news.
    pub(crate) fn replaced_since(&self, notice: &Notice) -> Option<u64> {
        let g = self.inner.lock().unwrap();
        let agent = g.agents.get(&notice.child_id)?;
        notice
            .process
            .is_some_and(|p| p != agent.process)
            .then_some(agent.process_since)
    }

    /// Whether `conn_id` belongs to an earlier process of `child_id`.
    pub(crate) fn is_retired_conn(&self, child_id: &str, conn_id: u64) -> bool {
        let g = self.inner.lock().unwrap();
        g.agents
            .get(child_id)
            .is_some_and(|a| a.retired_conns.contains(&conn_id))
    }

    fn send_notice(&self, notice: Notice) {
        let _ = self.notices.send(notice);
    }

    #[allow(clippy::too_many_arguments)]
    fn pump(
        &self,
        child_id: String,
        process: u64,
        stdout: tokio::process::ChildStdout,
        stderr: tokio::process::ChildStderr,
        mut stdin: tokio::process::ChildStdin,
        mut rx: mpsc::UnboundedReceiver<String>,
        mut child: tokio::process::Child,
        // Sent: the process is to be ended. The task that reaps it then signals
        // it, so never once its pid is free. [`wait_pid_gone`] signals by pid
        // and has no such guarantee.
    ) -> oneshot::Sender<()> {
        let hosted = self.clone();
        let out_id = child_id.clone();
        let mut reader = tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                hosted.on_line(&out_id, process, &line);
            }
        });
        let hosted_err = self.clone();
        let err_id = child_id.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                hosted_err.push_stderr(&err_id, process, &line);
            }
        });
        let hosted_in = self.clone();
        let in_id = child_id.clone();
        tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                if hosted_in.process_of(&in_id) != Some(process) {
                    break;
                }
                if stdin.write_all(line.as_bytes()).await.is_err()
                    || stdin.write_all(b"\n").await.is_err()
                    || stdin.flush().await.is_err()
                {
                    break;
                }
            }
            drop(stdin);
        });
        let hosted_wait = self.clone();
        let (end, ended) = oneshot::channel::<()>();
        tokio::spawn(async move {
            let status = tokio::select! {
                status = child.wait() => status,
                // A sender dropped unused asks for nothing.
                Ok(()) = ended => {
                    // Its own process group: the runner leads it.
                    if let Some(pid) = child.id() {
                        let _ = task::signal_group(pid, task::SIGKILL);
                    }
                    child.wait().await
                }
            };
            // The exit counts once what was said before it has been taken.
            if tokio::time::timeout(OUTPUT_DRAIN, &mut reader)
                .await
                .is_err()
            {
                reader.abort();
            }
            hosted_wait.on_exit(&child_id, process, status.ok().and_then(|s| s.code()));
        });
        end
    }

    /// End the group of `process`, if it is still the child's and running.
    fn end_process(&self, child_id: &str, process: u64) {
        let mut g = self.inner.lock().unwrap();
        let current = g.agents.get_mut(child_id).filter(|a| a.process == process);
        if let Some(end) = current.and_then(|a| a.end.take()) {
            let _ = end.send(());
        }
    }

    pub(crate) fn process_of(&self, child_id: &str) -> Option<u64> {
        self.inner
            .lock()
            .unwrap()
            .agents
            .get(child_id)
            .map(|a| a.process)
    }

    fn on_line(&self, child_id: &str, process: u64, line: &str) {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let mut completed: Option<oneshot::Sender<Value>> = None;
        #[allow(unused_assignments)]
        let mut parent = None;
        let mut forward = false;
        let mut ui_cancel: Option<String> = None;
        let mut cancel_to = None;
        let mut capped = Vec::new();
        let mut persist_settle = false;
        let mut attached = false;
        {
            let mut g = self.inner.lock().unwrap();
            let Some(agent) = g.agents.get_mut(child_id) else {
                return;
            };
            if agent.process != process {
                return;
            }
            parent = Some(agent.parent_session.clone());
            let typ = value.get("type").and_then(|t| t.as_str()).unwrap_or("");
            if typ == "response" {
                if let Some(id) = value.get("id").and_then(|i| i.as_str()) {
                    completed = agent.pending.remove(id);
                    let accepted = value.get("success").and_then(|s| s.as_bool()) != Some(false);
                    // One pi refuses leaves the process as it was.
                    if agent.unanswered.remove(id) && accepted {
                        agent.converses = true;
                        agent.unanswered.clear();
                    }
                    // Not a child that has been parked meanwhile.
                    if agent.user_input.remove(id) && accepted && agent.stdin.is_some() {
                        agent.driver = "user".into();
                        agent.last_user_ms = Some(now_ms());
                        agent.user_spoke = true;
                        attached = true;
                    }
                }
            } else {
                forward = true;
                match typ {
                    "agent_start" => {
                        agent.converses = true;
                        agent.unanswered.clear();
                        agent.activity = "running".into();
                        agent.idle_since = None;
                        agent.last_text.clear();
                        agent.last_settle = None;
                    }
                    "agent_settled" => {
                        agent.winding_down = false;
                        let aborted = value.get("aborted").and_then(|v| v.as_bool());
                        if agent.activity != "failed" {
                            agent.activity = "idle".into();
                            // Older pi omits `aborted`; do not treat that as completed.
                            agent.last_settle = Some(match aborted {
                                Some(true) => "aborted".into(),
                                Some(false) => "completed".into(),
                                None => "unknown".into(),
                            });
                        } else {
                            agent.last_settle = Some("failed".into());
                        }
                        agent.idle_since = Some(now_ms());
                        persist_settle = true;
                        capped = over_cap_ids(&g);
                    }
                    "message_end" => {
                        if let Some(text) = assistant_text(&value) {
                            agent.last_text =
                                proto::truncate_utf8_bytes(&text, proto::MAX_LAST_TEXT_BYTES);
                        }
                    }
                    "extension_ui_request" => {
                        let method = value.get("method").and_then(|m| m.as_str()).unwrap_or("");
                        let dialog = matches!(method, "select" | "confirm" | "input" | "editor");
                        if dialog && agent.watchers.is_empty() {
                            ui_cancel = value
                                .get("id")
                                .and_then(|i| i.as_str())
                                .map(|s| s.to_string());
                            cancel_to = agent.stdin.clone();
                            forward = false;
                        }
                    }
                    _ => {}
                }
            }
        }
        if persist_settle {
            let g = self.inner.lock().unwrap();
            let home = g.home.clone();
            if let Some(agent) = g.agents.get(child_id) {
                agent.persist(&home);
            }
        }
        if attached {
            self.emit_state(child_id);
        }
        if let Some(tx) = completed {
            let _ = tx.send(value.clone());
        }
        if let Some(rpc_id) = ui_cancel {
            // To the process that asked, not to whichever is current by now.
            if let Some(stdin) = cancel_to {
                let line = json!({"type":"extension_ui_response","id": rpc_id, "cancelled": true});
                let _ = stdin.send(line.to_string());
            }
            let home = self.inner.lock().unwrap().home.clone();
            crate::events::emit(
                &home,
                parent.as_deref(),
                "agent.ui_cancelled",
                Some(child_id),
                json!({ "rpc_id": rpc_id }),
            );
        }
        for id in capped {
            let _ = self.park_inner(&id, "warm-cap");
        }
        if forward {
            let event =
                if value.get("type").and_then(|t| t.as_str()) == Some("extension_ui_request") {
                    EventKind::AgentUi {
                        child_id: child_id.to_string(),
                        request: value,
                    }
                } else {
                    EventKind::AgentRpc {
                        child_id: child_id.to_string(),
                        record: value,
                    }
                };
            self.send_notice(Notice {
                parent_session: parent.unwrap_or_default(),
                child_id: child_id.to_string(),
                event,
                process: Some(process),
            });
            self.emit_state(child_id);
        }
    }

    fn push_stderr(&self, child_id: &str, process: u64, line: &str) {
        let mut g = self.inner.lock().unwrap();
        if let Some(agent) = g.agents.get_mut(child_id) {
            if agent.process == process {
                agent.stderr.push_str(line);
                agent.stderr.push('\n');
                if agent.stderr.len() > STDERR_KEPT {
                    let mut at = agent.stderr.len() - STDERR_KEPT;
                    while !agent.stderr.is_char_boundary(at) {
                        at += 1;
                    }
                    agent.stderr.drain(..at);
                }
            }
        }
    }

    fn on_exit(&self, child_id: &str, process: u64, code: Option<i32>) {
        let mut failed = false;
        let (parent, err) = {
            let mut g = self.inner.lock().unwrap();
            let home = g.home.clone();
            let Some(agent) = g.agents.get_mut(child_id) else {
                return;
            };
            if agent.process != process {
                return;
            }
            agent.stdin.take();
            agent.pid = 0;
            agent.unexited = false;
            agent.end = None;
            agent.end_due = None;
            agent.winding_down = false;
            let parent = agent.parent_session.clone();
            if agent.park_scheduled || agent.residency == "parked" {
                agent.residency = "parked".into();
                if agent.activity == "running" || agent.activity == "starting" {
                    agent.activity = "idle".into();
                }
            } else if code == Some(0) {
                agent.residency = if agent.session_file.is_some() {
                    "parked".into()
                } else {
                    "none".into()
                };
                agent.activity = "idle".into();
            } else {
                agent.activity = "failed".into();
                agent.residency = if agent.session_file.is_some() {
                    "parked".into()
                } else {
                    "none".into()
                };
                failed = true;
            }
            agent.idle_since = Some(now_ms());
            agent.user_input.clear();
            for (_, tx) in agent.pending.drain() {
                let _ = tx.send(json!({"success": false, "error": "process exited"}));
            }
            agent.persist(&home);
            // Under the same hold: a start that follows cannot turn this into
            // news of its own process.
            self.send_notice(agent.state_notice());
            (parent, agent.stderr.clone())
        };
        if failed {
            let home = self.inner.lock().unwrap().home.clone();
            crate::events::emit(
                &home,
                Some(&parent),
                "agent.exit",
                Some(child_id),
                json!({ "error": err, "exit_code": code }),
            );
        }
    }

    fn load(&self) {
        let home = self.inner.lock().unwrap().home.clone();
        let dir = home.join("agents");
        let mut claimed = false;
        let mut named = Vec::new();
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            let Ok(disk) = serde_json::from_slice::<DiskAgent>(&bytes) else {
                named.extend(session_migration::recorded_file(&bytes));
                continue;
            };
            named.extend(disk.session_file.as_deref().map(PathBuf::from));
            let mut agent = Agent::new(
                &disk.child_id,
                &disk.parent_session,
                &disk.run_id,
                &disk.name,
                &disk.token,
                disk.argv,
                disk.cwd,
            );
            agent.residency = "parked".into();
            agent.activity = "idle".into();
            agent.env = disk.env;
            // A move the daemon died in the middle of is finished here.
            agent.session_file = disk
                .session_file
                .as_deref()
                .and_then(|f| session_migration::repointed(&home, f))
                .or_else(|| disk.session_file.clone());
            agent.pi_session_id = disk.pi_session_id;
            agent.cache_expires_at = disk.cache_expires_at;
            agent.cache_lifetime_ms = disk.cache_lifetime_ms;
            agent.pi_version = disk.pi_version;
            agent.last_text =
                proto::truncate_utf8_bytes(&disk.last_text, proto::MAX_LAST_TEXT_BYTES);
            agent.last_settle = disk.last_settle;
            agent.driver = "parent".into();
            // A record an earlier version left claimed says so only here, and
            // the rewrite below drops it.
            if disk.driver == "external" {
                if let Some(file) = disk.session_file.as_deref() {
                    self.inner.lock().unwrap().claims.add(Path::new(file));
                    claimed = true;
                }
            }
            // Before the rewrite below, which moves the mtime.
            agent.idle_since = disk.idle_since.or_else(|| {
                let at = std::fs::metadata(&path).and_then(|m| m.modified()).ok()?;
                let at = at.duration_since(std::time::UNIX_EPOCH).ok()?;
                Some(at.as_millis() as u64)
            });
            agent.persist(&home);
            let mut g = self.inner.lock().unwrap();
            if let Some(file) = agent.session_file.clone() {
                g.by_file.insert(file, agent.child_id.clone());
            }
            g.agents.insert(agent.child_id.clone(), agent);
        }
        // Before any record is reclaimed: they name the directories.
        session_migration::note_directories(&home, named.into_iter());
        if claimed {
            let mut g = self.inner.lock().unwrap();
            if let Err(e) = session_files::sync_claims(&mut g, false) {
                crate::lifecycle::log_line(&home, &format!("claimed sessions not saved: {e}"));
            }
        }
    }
}

/// The reclaimable records over the caps, the longest parked first: each
/// parent session's down to its cap, then all of them down to the global one.
fn over_record_caps(g: &Inner) -> Vec<String> {
    let mut parked: Vec<&Agent> = g.agents.values().filter(|a| a.is_reclaimable()).collect();
    parked.sort_by_key(|a| (a.idle_since, &a.child_id));
    let mut per_parent: HashMap<&str, usize> = HashMap::new();
    for a in &parked {
        *per_parent.entry(&a.parent_session).or_default() += 1;
    }
    let mut over = Vec::new();
    parked.retain(|a| {
        let count = per_parent.entry(&a.parent_session).or_default();
        let excess = *count > crate::gc::MAX_PARKED_AGENTS_PER_SESSION;
        if excess {
            *count -= 1;
            over.push(a.child_id.clone());
        }
        !excess
    });
    let excess = parked.len().saturating_sub(crate::gc::MAX_PARKED_AGENTS);
    over.extend(parked.iter().take(excess).map(|a| a.child_id.clone()));
    over
}

fn over_cap_ids(g: &Inner) -> Vec<String> {
    let limits = limits_of(&g.home);
    let mut idle: Vec<(String, u64)> = g
        .agents
        .values()
        .filter(|a| a.residency == "warm" && a.activity != "running" && a.activity != "starting")
        .map(|a| (a.child_id.clone(), a.idle_since.unwrap_or(0)))
        .collect();
    if idle.len() <= limits.max_warm {
        return Vec::new();
    }
    idle.sort_by_key(|(_, t)| *t);
    let extra = idle.len() - limits.max_warm;
    idle.into_iter().take(extra).map(|(id, _)| id).collect()
}

fn resolve_id(g: &Inner, session_id: Option<&str>, session_file: Option<&str>) -> Option<String> {
    if let Some(s) = session_id {
        if g.agents.contains_key(s) {
            return Some(s.to_string());
        }
        if let Some(id) = g
            .agents
            .values()
            .find(|a| a.pi_session_id.as_deref() == Some(s))
            .map(|a| a.child_id.clone())
        {
            return Some(id);
        }
    }
    session_file.and_then(|f| session_files::child_by_file(g, f))
}

async fn wait_pid_gone(pid: u32) {
    if pid == 0 || !task::pid_alive(pid) {
        return;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while task::pid_alive(pid) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // deferred: checking `pid` against the task that reaps it before it is signalled | impact: it was read before the wait; while its process is unreaped the number is that process's, but once reaped nothing here stops a reuse within the wait, and a new group led by that number would be killed | trigger: a report of an unrelated process group killed as a child was restarted or taken over
    if task::pid_alive(pid) {
        let _ = task::signal_group(pid, task::SIGKILL);
        let hard = tokio::time::Instant::now() + Duration::from_secs(2);
        while task::pid_alive(pid) && tokio::time::Instant::now() < hard {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

impl Agent {
    fn new(
        child_id: &str,
        parent: &str,
        run_id: &str,
        name: &str,
        token: &str,
        argv: Vec<String>,
        cwd: String,
    ) -> Self {
        Agent {
            child_id: child_id.to_string(),
            parent_session: parent.to_string(),
            run_id: run_id.to_string(),
            name: name.to_string(),
            token: token.to_string(),
            argv,
            cwd,
            env: HashMap::new(),
            residency: "none".into(),
            activity: "starting".into(),
            driver: "parent".into(),
            claimers: Vec::new(),
            claimed_from: None,
            pid: 0,
            session_file: None,
            starting: false,
            pinned: None,
            awaited: Vec::new(),
            pi_session_id: None,
            cache_expires_at: None,
            cache_lifetime_ms: None,
            cache_tier: None,
            pi_version: None,
            idle_since: None,
            last_user_ms: None,
            user_spoke: false,
            user_input: HashSet::new(),
            converses: false,
            unanswered: HashSet::new(),
            last_text: String::new(),
            last_settle: None,
            child_conn: None,
            watchers: HashSet::new(),
            stdin: None,
            pending: HashMap::new(),
            comms: HashMap::new(),
            stderr: String::new(),
            process: 0,
            process_since: 0,
            unexited: false,
            end: None,
            end_due: None,
            winding_down: false,
            retired_conns: HashSet::new(),
            park_scheduled: false,
        }
    }

    /// Warm, or parked with its process still starting or in a turn.
    fn is_at_work(&self) -> bool {
        self.residency == "warm"
            || self.winding_down
            // A turn that began after the park.
            || (self.unexited && matches!(self.activity.as_str(), "running" | "starting"))
    }

    /// Warm, or with a process that has not exited and had its output read.
    fn is_live(&self) -> bool {
        self.residency == "warm" || self.unexited
    }

    /// Alive, starting or in a user's hands.
    fn may_be_using_its_file(&self) -> bool {
        self.is_live()
            || self.starting
            || !self.awaited.is_empty()
            || matches!(self.activity.as_str(), "running" | "starting")
            || self.driver != "parent"
    }

    /// The record may go: no process, and no user's pi holding the child.
    fn is_reclaimable(&self) -> bool {
        !self.is_live() && self.awaited.is_empty() && self.driver != "external"
    }

    /// Whether the running process may be given text that assumes
    /// `conversation`. `archived`: what [`start::archived`] said, read only
    /// for [`Conversation::Fresh`].
    fn admits(
        &self,
        conversation: Conversation,
        archive: &Path,
        archived: &Result<Vec<PathBuf>, String>,
    ) -> Result<(), ProtoError> {
        let refused = |code, why: &str| Err(ProtoError::new(code, why));
        match conversation {
            Conversation::Unsaid => Ok(()),
            Conversation::Required if self.converses => Ok(()),
            Conversation::Required => refused(
                proto::E_NO_SESSION,
                if self.unanswered.is_empty() {
                    "the child's process has no conversation; nothing was sent"
                } else {
                    "the child's first input has not been answered; nothing was sent"
                },
            ),
            Conversation::Fresh if self.converses => refused(
                proto::E_SESSION_EXISTS,
                "the child already has a conversation; it is not given its task again",
            ),
            Conversation::Fresh if !self.unanswered.is_empty() => refused(
                proto::E_SESSION_EXISTS,
                "the child's first input has not been answered; it is not given its task again",
            ),
            // None in the process; nor may there be one on disk.
            Conversation::Fresh => {
                let names = start::Names {
                    cwd: &self.cwd,
                    archive,
                    recorded: self.session_file.as_deref(),
                    named: None,
                    argv_named: session_files::session_flag(&self.argv),
                    requested: false,
                };
                start::choose(conversation, &names, archived).map(|_| ())
            }
        }
    }

    fn stop_awaiting(&mut self, file: Option<&str>) {
        if let Some(at) = self.awaited.iter().position(|f| Some(f.as_str()) == file) {
            self.awaited.remove(at);
        }
    }

    fn parent_session_claimed_externally(&self) -> bool {
        self.residency == "parked" && self.driver == "external"
    }

    fn notice(&self) -> crate::proto::HostedNotice {
        crate::proto::HostedNotice {
            child_id: self.child_id.clone(),
            residency: self.residency.clone(),
            activity: self.activity.clone(),
            driver: self.driver.clone(),
            parent_session: Some(self.parent_session.clone()),
            session_file: self.session_file.clone(),
            cache_expires_at: self.cache_expires_at,
            cache_lifetime_ms: self.cache_lifetime_ms,
            pi_version: self.pi_version.clone(),
            last_text: (!self.last_text.is_empty()).then(|| self.last_text.clone()),
            last_settle: self.last_settle.clone(),
        }
    }

    fn public_json(&self) -> Value {
        json!({
            "child_id": self.child_id,
            "pid": self.pid,
            "residency": self.residency,
            "activity": self.activity,
            "driver": self.driver,
            "session_file": self.session_file,
            "session_id": self.pi_session_id,
            "cache_expires_at": self.cache_expires_at,
            "cache_lifetime_ms": self.cache_lifetime_ms,
            "pi_version": self.pi_version,
            "run_id": self.run_id,
            "name": self.name,
            "last_text": self.last_text,
            "last_settle": self.last_settle,
        })
    }

    fn state_event(&self) -> EventKind {
        EventKind::AgentState {
            child_id: self.child_id.clone(),
            residency: self.residency.clone(),
            activity: self.activity.clone(),
            driver: self.driver.clone(),
            pid: self.pid,
            session_file: self.session_file.clone(),
            cache_expires_at: self.cache_expires_at,
            session_id: self.pi_session_id.clone(),
            cache_lifetime_ms: self.cache_lifetime_ms,
            pi_version: self.pi_version.clone(),
        }
    }

    fn state_notice(&self) -> Notice {
        Notice {
            parent_session: self.parent_session.clone(),
            child_id: self.child_id.clone(),
            event: self.state_event(),
            process: Some(self.process),
        }
    }

    fn persist(&self, home: &Path) {
        let dir = home.join("agents");
        let _ = std::fs::create_dir_all(&dir);
        let disk = DiskAgent {
            child_id: self.child_id.clone(),
            // The parent's, not a pi's that has the child for now: none is
            // connected to a daemon that reads this.
            parent_session: self
                .claimed_from
                .clone()
                .unwrap_or_else(|| self.parent_session.clone()),
            run_id: self.run_id.clone(),
            name: self.name.clone(),
            token: self.token.clone(),
            argv: self.argv.clone(),
            cwd: self.cwd.clone(),
            env: self.env.clone(),
            residency: self.residency.clone(),
            activity: self.activity.clone(),
            driver: self.driver.clone(),
            session_file: self.session_file.clone(),
            pi_session_id: self.pi_session_id.clone(),
            cache_expires_at: self.cache_expires_at,
            cache_lifetime_ms: self.cache_lifetime_ms,
            pi_version: self.pi_version.clone(),
            idle_since: self.idle_since,
            last_text: self.last_text.clone(),
            last_settle: self.last_settle.clone(),
        };
        if let Ok(bytes) = serde_json::to_vec_pretty(&disk) {
            let path = dir.join(format!("{}.json", self.child_id));
            if std::fs::write(&path, bytes).is_ok() {
                // The record holds provider credentials. Only the owner should read it.
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
                }
            }
        }
    }
}

// Sibling routing uses run ids stored on both agents. A source of `ch_…` is a
// sibling only when both share a run. Checked by the caller via `route_sibling`.
impl Hosted {
    pub fn same_run(&self, a: &str, b: &str) -> bool {
        let g = self.inner.lock().unwrap();
        match (g.agents.get(a), g.agents.get(b)) {
            (Some(x), Some(y)) => x.run_id == y.run_id,
            _ => false,
        }
    }
}

/// Held over a started process's handshake. A request dropped in it (an
/// upgrade pauses requests) leaves nobody to finish the start, so the child is
/// parked. A start that succeeded or failed is no longer `starting`.
struct Handshake<'a> {
    hosted: &'a Hosted,
    child_id: &'a str,
    process: u64,
}

impl Drop for Handshake<'_> {
    fn drop(&mut self) {
        {
            let mut g = self.hosted.inner.lock().unwrap();
            let Some(agent) = g
                .agents
                .get_mut(self.child_id)
                .filter(|a| a.process == self.process && a.starting)
            else {
                return;
            };
            agent.starting = false;
            agent.pinned = None;
        }
        let _ = self.hosted.park_inner(self.child_id, "abandoned");
    }
}

struct Spawned {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    stdout: tokio::process::ChildStdout,
    stderr: tokio::process::ChildStderr,
    pid: u32,
}

async fn spawn_rpc(
    argv: &[String],
    cwd: &str,
    env: &HashMap<String, String>,
) -> std::io::Result<Spawned> {
    let runner = task::runner_exe()?;
    let mut cmd = crate::sys::command_tokio(runner);
    cmd.arg("__rpc");
    cmd.args(argv);
    cmd.current_dir(cwd);
    cmd.env_clear().envs(env);
    cmd.stdin(std::process::Stdio::piped());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    cmd.kill_on_drop(true);
    #[cfg(unix)]
    let status_write = {
        let life = task::lifeline()?;
        let (status_read, status_write) = crate::sys::pipe_cloexec()?;
        let status_write = crate::sys::dup_cloexec_high(&status_write)?;
        crate::sys::apply_runner_setup_tokio(
            &mut cmd,
            life.read.as_raw_fd(),
            status_write.as_raw_fd(),
        );
        // Keep the read end alive so a write on the status pipe does not die with EPIPE.
        std::mem::forget(status_read);
        status_write
    };
    let mut child = cmd.spawn()?;
    #[cfg(unix)]
    drop(status_write); // the runner has its copy at fd 4; drop ours so the number is not reused as stdin
    let pid = child.id().unwrap_or(0);
    #[cfg(windows)]
    if let Some(handle) = child.raw_handle() {
        let _ = crate::sys::assign_job(pid, handle);
    }
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| std::io::Error::other("stderr"))?;
    Ok(Spawned {
        child,
        stdin,
        stdout,
        stderr,
        pid,
    })
}

/// Whether `op` puts something into the child's conversation: not a read, an
/// abort, a queue clear or a setting.
fn adds_to_conversation(op: &str) -> bool {
    !matches!(
        op,
        "abort"
            | "clear_queue"
            | "get_state"
            | "get_entries"
            | "get_last_assistant_text"
            | "get_session_stats"
            | "set_steering_mode"
    )
}

fn rpc_line(id: &str, op: &str, text: &str, since: Option<&str>) -> String {
    let body = match op {
        "prompt" => json!({"id": id, "type": "prompt", "message": text}),
        "prompt_steer" => {
            json!({"id": id, "type": "prompt", "message": text, "streamingBehavior": "steer"})
        }
        "prompt_follow" => {
            json!({"id": id, "type": "prompt", "message": text, "streamingBehavior": "followUp"})
        }
        "abort" => json!({"id": id, "type": "abort"}),
        "clear_queue" => json!({"id": id, "type": "clear_queue"}),
        "get_state" => json!({"id": id, "type": "get_state"}),
        "get_last_assistant_text" => json!({"id": id, "type": "get_last_assistant_text"}),
        "get_entries" => {
            let mut v = json!({"id": id, "type": "get_entries"});
            if let Some(since) = since.filter(|s| !s.is_empty()) {
                v["since"] = json!(since);
            }
            v
        }
        "get_session_stats" => json!({"id": id, "type": "get_session_stats"}),
        "set_steering_mode" => json!({"id": id, "type": "set_steering_mode", "mode": "all"}),
        _ => json!({"id": id, "type": op, "message": text}),
    };
    body.to_string()
}

fn assistant_text(value: &Value) -> Option<String> {
    let message = value.get("message")?;
    if message.get("role").and_then(|r| r.as_str()) != Some("assistant") {
        return None;
    }
    let content = message.get("content")?.as_array()?;
    let text: String = content
        .iter()
        .filter_map(|c| c.get("text").and_then(|t| t.as_str()))
        .collect::<Vec<_>>()
        .join("");
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn fresh_token() -> String {
    let mut buf = [0u8; 16];
    proto::random_bytes(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// How long a crashed parent may stay gone before running children are aborted.
/// `hosted.parentDisconnectGraceMs` in config.json; 0 (default) aborts immediately.
pub fn parent_disconnect_grace_ms(home: &Path) -> u64 {
    let Ok(text) = std::fs::read_to_string(home.join("config.json")) else {
        return 0;
    };
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        return 0;
    };
    if let Some(n) = v
        .get("hosted")
        .and_then(|h| h.get("parentDisconnectGraceMs"))
        .and_then(|n| n.as_u64())
    {
        return n;
    }
    // Detach-on-shutdown claims children survive a socket close; that is only
    // true if abort is delayed. 15s matches the documented reconnect window.
    let detach = v
        .get("session")
        .and_then(|s| s.get("detachOnShutdown"))
        .and_then(|n| n.as_bool())
        == Some(true);
    if detach {
        15_000
    } else {
        0
    }
}

fn limits_of(home: &Path) -> Limits {
    let mut limits = Limits {
        idle_min: 120_000,
        grace: 15_000,
        idle_max: 3_600_000,
        max_warm: 4,
    };
    let Ok(text) = std::fs::read_to_string(home.join("config.json")) else {
        return limits;
    };
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        return limits;
    };
    if let Some(sub) = v.get("subagent") {
        limits.idle_min = u64_field(sub, "idleMinMs", limits.idle_min);
        limits.grace = u64_field(sub, "idleGraceMs", limits.grace);
        limits.idle_max = u64_field(sub, "idleMaxMs", limits.idle_max);
    }
    if let Some(n) = v.get("maxWarmAgents").and_then(|n| n.as_u64()) {
        if n >= 1 {
            limits.max_warm = n as usize;
        }
    }
    limits
}

fn u64_field(v: &Value, key: &str, default: u64) -> u64 {
    v.get(key)
        .and_then(|n| n.as_u64())
        .filter(|n| *n > 0)
        .unwrap_or(default)
}

fn park_due_at(idle_since: u64, cache_expires_at: Option<u64>, limits: &Limits) -> u64 {
    let min = idle_since.saturating_add(limits.idle_min);
    let max = idle_since.saturating_add(limits.idle_max);
    let cache = cache_expires_at
        .map(|e| e.saturating_add(limits.grace))
        .unwrap_or(min);
    min.max(cache).min(max.max(min))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::time::Duration;

    /// Closing the daemon's stdin must produce EOF in the wrapper.
    /// If `status_write` is dropped before spawn, that fd number is reused as
    /// the stdin write end and `dup2` copies it onto fd 4, so closing stdin
    /// never reaches the child.
    #[cfg(unix)]
    #[tokio::test]
    async fn closing_stdin_ends_the_rpc_wrapper() {
        let env: HashMap<String, String> = std::env::vars().collect();
        let mut spawned = spawn_rpc(&["/bin/cat".into()], "/", &env)
            .await
            .expect("spawn /bin/cat via the rpc wrapper");
        assert!(spawned.pid > 0);
        drop(spawned.stdin);
        drop(spawned.stdout);
        drop(spawned.stderr);
        let status = tokio::time::timeout(Duration::from_secs(3), spawned.child.wait())
            .await
            .expect("the rpc wrapper must exit after stdin is closed")
            .expect("wait");
        assert!(
            status.success(),
            "cat should exit 0 on stdin EOF, got {status}"
        );
    }

    #[test]
    fn parent_close_grace_is_cancelled_or_expires() {
        let dir =
            std::env::temp_dir().join(format!("pi-famulus-hosted-grace-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let hosted = Hosted::new(dir.clone(), tx);
        hosted.schedule_parent_close("sess-a", 100);
        hosted.schedule_parent_close("sess-a", 50); // first deadline kept
        assert!(hosted.tick(99).is_empty());
        assert_eq!(hosted.tick(100), vec!["sess-a".to_string()]);
        assert!(hosted.tick(200).is_empty());
        hosted.schedule_parent_close("sess-b", 300);
        hosted.cancel_parent_close("sess-b");
        assert!(hosted.tick(300).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parent_disconnect_grace_reads_hosted_section() {
        let dir = std::env::temp_dir().join(format!(
            "pi-famulus-hosted-grace-cfg-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(parent_disconnect_grace_ms(&dir), 0);
        std::fs::write(
            dir.join("config.json"),
            r#"{"hosted":{"parentDisconnectGraceMs":15000}}"#,
        )
        .unwrap();
        assert_eq!(parent_disconnect_grace_ms(&dir), 15000);
        std::fs::write(
            dir.join("config.json"),
            r#"{"session":{"detachOnShutdown":true}}"#,
        )
        .unwrap();
        assert_eq!(parent_disconnect_grace_ms(&dir), 15_000);
        std::fs::write(
            dir.join("config.json"),
            r#"{"session":{"detachOnShutdown":true},"hosted":{"parentDisconnectGraceMs":0}}"#,
        )
        .unwrap();
        assert_eq!(parent_disconnect_grace_ms(&dir), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod last_text_tests {
    use super::*;

    #[test]
    fn a_long_reply_is_cut_when_received_and_when_loaded() {
        let home = std::env::temp_dir().join(format!(
            "pi-famulus-last-text-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let (notices, _rx) = mpsc::unbounded_channel();
        let hosted = Hosted::new(home.clone(), notices.clone());
        hosted.insert_warm_for_test("ch_long", "parent");
        let text = "x".repeat(proto::MAX_LAST_TEXT_BYTES + 1);
        let line = json!({"type": "message_end", "message": {
            "role": "assistant", "content": [{"type": "text", "text": text}],
        }});
        hosted.on_line("ch_long", 0, &line.to_string());
        let kept = |hosted: &Hosted| {
            let g = hosted.inner.lock().unwrap();
            g.agents["ch_long"].notice().last_text.unwrap()
        };
        let received = kept(&hosted);
        assert!(received.len() <= proto::MAX_LAST_TEXT_BYTES);
        assert!(received.starts_with("xxx"));

        // A record written by an earlier version.
        {
            let mut g = hosted.inner.lock().unwrap();
            let agent = g.agents.get_mut("ch_long").unwrap();
            agent.last_text = text;
            agent.persist(&home);
        }
        assert!(kept(&Hosted::new(home.clone(), notices)).len() <= proto::MAX_LAST_TEXT_BYTES);
        std::fs::remove_dir_all(&home).ok();
    }
}

#[cfg(test)]
mod process_tests {
    use super::*;

    /// A warm, idle child whose process is number `process`: what it is sent
    /// arrives on the returned channel.
    pub(super) fn warm_child(
        tag: &str,
        process: u64,
    ) -> (PathBuf, Hosted, mpsc::UnboundedReceiver<String>) {
        let home = std::env::temp_dir().join(format!(
            "pi-famulus-process-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&home).unwrap();
        let (notices, _) = mpsc::unbounded_channel();
        let hosted = Hosted::new(home.clone(), notices);
        hosted.insert_warm_for_test("ch_a", "parent");
        let (stdin, sent) = mpsc::unbounded_channel();
        {
            let mut g = hosted.inner.lock().unwrap();
            let agent = g.agents.get_mut("ch_a").unwrap();
            agent.activity = "idle".into();
            agent.idle_since = Some(now_ms());
            agent.stdin = Some(stdin);
            agent.process = process;
        }
        (home, hosted, sent)
    }

    #[tokio::test]
    async fn no_request_reaches_a_process_it_was_not_asked_of() {
        let (home, hosted, mut sent) = warm_child("asked", 5);
        for op in ["abort", "clear_queue", "get_state", "prompt"] {
            let refused = hosted
                .rpc_ready("ch_a", op, "hi", "parent", None, (4, Conversation::Unsaid))
                .await
                .unwrap_err();
            assert!(refused.message.contains("restarted"), "{}", refused.message);
        }
        hosted.rpc_nowait("ch_a", 4, "abort");
        assert!(sent.try_recv().is_err(), "sent to the replacement");
        hosted.rpc_nowait("ch_a", 5, "abort");
        assert!(sent.try_recv().unwrap().contains("abort"));
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn the_output_and_exit_of_a_replaced_process_change_nothing() {
        let (home, hosted, _sent) = warm_child("late", 5);
        hosted.on_line("ch_a", 4, r#"{"type":"agent_start"}"#);
        hosted.push_stderr("ch_a", 4, "old");
        hosted.on_exit("ch_a", 4, Some(1));
        let g = hosted.inner.lock().unwrap();
        let agent = &g.agents["ch_a"];
        assert_eq!(agent.activity, "idle");
        assert_eq!(agent.residency, "warm");
        assert!(agent.stdin.is_some(), "the new process's stdin was closed");
        assert!(agent.stderr.is_empty());
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn stderr_over_the_limit_is_cut_between_characters() {
        let (home, hosted, mut sent) = warm_child("stderr", 5);
        // Three bytes each: the last 4000 bytes begin inside one.
        let line = format!("{}x", "\u{4e2d}".repeat(2000));
        hosted.push_stderr("ch_a", 5, &line);
        hosted.push_stderr("ch_a", 5, "after");

        let kept = hosted.inner.lock().unwrap().agents["ch_a"].stderr.clone();
        assert!(kept.len() <= STDERR_KEPT, "{} bytes", kept.len());
        assert!(kept.ends_with("\u{4e2d}x\nafter\n"));
        hosted.rpc_nowait("ch_a", 5, "abort");
        assert!(sent.try_recv().unwrap().contains("abort"));
        std::fs::remove_dir_all(&home).ok();
    }

    /// A request dropped in the handshake, as an upgrade's pause drops it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_dropped_start_leaves_no_child_starting() {
        let (home, hosted, _sent) = warm_child("dropped", 5);
        let starting = hosted.spawn(
            "parent",
            "ch_b",
            "run",
            "name",
            vec!["/bin/sleep".into(), "30".into()],
            "/".into(),
            HashMap::new(),
            None,
            Conversation::Unsaid,
        );
        let waited = tokio::time::timeout(Duration::from_millis(500), starting).await;
        assert!(waited.is_err(), "the start ended by itself");

        {
            let g = hosted.inner.lock().unwrap();
            let agent = &g.agents["ch_b"];
            assert_eq!(agent.residency, "parked");
            assert_eq!(agent.activity, "idle");
            assert!(!agent.starting && agent.pinned.is_none());
        }
        // It does not read its stdin, so it is ended.
        let pid = hosted.inner.lock().unwrap().agents["ch_b"].pid;
        assert_eq!(hosted.end_all().await, ["ch_b"]);
        assert!(!task::pid_alive(pid));
        std::fs::remove_dir_all(&home).ok();
    }

    #[tokio::test]
    async fn a_start_is_refused_while_the_previous_process_cannot_be_ended() {
        let (home, hosted, _sent) = warm_child("stuck", 5);
        hosted.park("ch_a", "test").unwrap();
        // No pid to signal and nothing that will report an exit.
        hosted
            .inner
            .lock()
            .unwrap()
            .agents
            .get_mut("ch_a")
            .unwrap()
            .unexited = true;

        let refused = hosted
            .spawn(
                "parent",
                "ch_a",
                "run",
                "name",
                vec!["/bin/cat".into()],
                "/".into(),
                HashMap::new(),
                None,
                Conversation::Unsaid,
            )
            .await
            .unwrap_err();

        assert!(
            refused.message.contains("has not exited"),
            "{}",
            refused.message
        );
        let g = hosted.inner.lock().unwrap();
        assert_eq!(g.agents["ch_a"].process, 5, "a second process was taken");
        assert_eq!(g.agents["ch_a"].residency, "parked");
        std::fs::remove_dir_all(&home).ok();
    }

    #[tokio::test]
    async fn a_waiting_start_holds_its_file_and_lets_go_when_refused() {
        let (home, hosted, _sent) = warm_child("held", 5);
        hosted.park("ch_a", "test").unwrap();
        hosted
            .inner
            .lock()
            .unwrap()
            .agents
            .get_mut("ch_a")
            .unwrap()
            .unexited = true;
        let file = home.join("chosen.jsonl");
        let argv = vec![
            "/bin/cat".into(),
            "--session".into(),
            file.display().to_string(),
        ];
        let used = || {
            let mut g = hosted.inner.lock().unwrap();
            let real = claims::resolve(&file).unwrap();
            session_files::in_use(&mut g)
                .unwrap()
                .referenced
                .contains_key(&real)
        };

        let starting = hosted.spawn(
            "parent",
            "ch_a",
            "run",
            "name",
            argv,
            "/".into(),
            HashMap::new(),
            None,
            Conversation::Unsaid,
        );
        let looking = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            used()
        };
        let (refused, held) = tokio::join!(starting, looking);

        assert!(held, "not held over the wait");
        assert!(refused.is_err());
        assert!(!used(), "held after the refusal");
        std::fs::remove_dir_all(&home).ok();
    }

    /// Exited but not yet read, so with no pid to show for it.
    #[test]
    fn the_record_stays_until_the_exit_has_been_taken() {
        let (home, hosted, _sent) = warm_child("unread", 5);
        hosted.park("ch_a", "test").unwrap();
        hosted
            .inner
            .lock()
            .unwrap()
            .agents
            .get_mut("ch_a")
            .unwrap()
            .unexited = true;

        assert!(hosted.reclaim_records(Some(0)).is_empty());
        hosted.on_exit("ch_a", 5, Some(0));
        assert_eq!(hosted.reclaim_records(Some(0)), ["ch_a"]);
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn a_failed_start_speaks_only_of_the_process_it_started() {
        let (home, hosted, _sent) = warm_child("failed", 5);
        let state = |hosted: &Hosted| {
            let g = hosted.inner.lock().unwrap();
            let a = &g.agents["ch_a"];
            (a.residency.clone(), a.activity.clone(), a.stdin.is_some())
        };
        let before = state(&hosted);
        hosted.mark_failed("ch_a", 4, "gone");
        assert_eq!(
            state(&hosted),
            before,
            "an earlier start failed the new process"
        );

        hosted.park("ch_a", "test").unwrap();
        hosted
            .inner
            .lock()
            .unwrap()
            .agents
            .get_mut("ch_a")
            .unwrap()
            .pinned = Some("chosen.jsonl".into());
        hosted.mark_failed("ch_a", 5, "gone");
        assert_eq!(state(&hosted).0, "parked", "the park was undone");
        let pinned = hosted.inner.lock().unwrap().agents["ch_a"].pinned.clone();
        assert_eq!(pinned, None, "a start that failed still holds its file");
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn only_a_parked_process_that_outstays_its_time_is_ended() {
        let (home, hosted, _sent) = warm_child("outstay", 5);
        let watch = |hosted: &Hosted| {
            let (end, ended) = oneshot::channel();
            let mut g = hosted.inner.lock().unwrap();
            let agent = g.agents.get_mut("ch_a").unwrap();
            agent.unexited = true;
            agent.end = Some(end);
            ended
        };
        let mut ended = watch(&hosted);
        hosted.park("ch_a", "test").unwrap();
        hosted.tick(1_000);
        hosted.tick(1_000 + PARK_EXIT_MS - 1);
        assert!(ended.try_recv().is_err(), "ended before its time");
        hosted.tick(1_000 + PARK_EXIT_MS);
        assert!(ended.try_recv().is_ok(), "not ended");
        assert!(hosted.reclaim_records(Some(0)).is_empty(), "not yet exited");

        // One that exits by itself is never signalled.
        let mut ended = watch(&hosted);
        hosted.on_exit("ch_a", 5, Some(0));
        hosted.tick(1_000 + 3 * PARK_EXIT_MS);
        assert!(matches!(
            ended.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        ));
        assert_eq!(hosted.reclaim_records(Some(0)), ["ch_a"]);
        std::fs::remove_dir_all(&home).ok();
    }

    /// Send `op` for a user and have the process answer it.
    async fn asked_by_user(
        hosted: &Hosted,
        sent: &mut mpsc::UnboundedReceiver<String>,
        op: &str,
        accept: bool,
    ) {
        let asking = hosted.rpc_ready("ch_a", op, "hi", "user", None, (5, Conversation::Unsaid));
        let answering = async {
            let line: Value = serde_json::from_str(&sent.recv().await.unwrap()).unwrap();
            let reply = json!({"type": "response", "id": line["id"], "success": accept});
            hosted.on_line("ch_a", 5, &reply.to_string());
        };
        let _ = tokio::join!(asking, answering);
    }

    /// Past the time an idle child is kept warm.
    fn parks_when_idle(hosted: &Hosted) -> bool {
        hosted.tick(now_ms() + 30 * 60 * 1000);
        hosted.inner.lock().unwrap().agents["ch_a"].residency == "parked"
    }

    #[tokio::test]
    async fn a_look_does_not_restart_the_idle_clock() {
        for op in [
            "get_entries",
            "get_state",
            "get_session_stats",
            "get_last_assistant_text",
            "abort",
            "clear_queue",
        ] {
            let (home, hosted, mut sent) = warm_child("look", 5);
            let clock = |hosted: &Hosted| hosted.inner.lock().unwrap().agents["ch_a"].idle_since;
            hosted
                .inner
                .lock()
                .unwrap()
                .agents
                .get_mut("ch_a")
                .unwrap()
                .idle_since = Some(1);

            asked_by_user(&hosted, &mut sent, op, true).await;

            assert_eq!(clock(&hosted), Some(1), "{op}");
            std::fs::remove_dir_all(&home).ok();
        }
    }

    /// A prompt pi refuses, or takes without starting a turn, leaves a clock
    /// running.
    #[tokio::test]
    async fn a_users_prompt_with_no_turn_still_leaves_the_child_to_be_parked() {
        for accept in [false, true] {
            let (home, hosted, mut sent) = warm_child("no-turn", 5);

            asked_by_user(&hosted, &mut sent, "prompt", accept).await;

            assert!(parks_when_idle(&hosted), "accepted: {accept}");
            std::fs::remove_dir_all(&home).ok();
        }
    }

    #[test]
    fn a_parked_child_counts_while_its_process_is_in_a_turn() {
        let (home, hosted, _sent) = warm_child("winding", 5);
        let process = |hosted: &Hosted| {
            hosted
                .inner
                .lock()
                .unwrap()
                .agents
                .get_mut("ch_a")
                .unwrap()
                .unexited = true;
        };
        process(&hosted);
        hosted.park("ch_a", "test").unwrap();
        assert_eq!(hosted.warm_count(), 0, "parked idle, about to exit");

        // A turn that starts after the park.
        hosted.on_line("ch_a", 5, r#"{"type":"agent_start"}"#);
        assert_eq!(hosted.warm_count(), 1);
        hosted.on_line("ch_a", 5, r#"{"type":"agent_settled"}"#);
        assert_eq!(hosted.warm_count(), 0, "the turn has ended");

        hosted.on_line("ch_a", 5, r#"{"type":"agent_start"}"#);
        hosted.park("ch_a", "test").unwrap();
        hosted.park("ch_a", "test").unwrap();
        assert_eq!(hosted.warm_count(), 1, "parked in a turn");
        hosted.on_exit("ch_a", 5, Some(0));
        assert_eq!(hosted.warm_count(), 0, "exited");
        std::fs::remove_dir_all(&home).ok();
    }
}
