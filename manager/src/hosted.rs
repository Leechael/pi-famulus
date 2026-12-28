//! Hosted subagents: one `pi --mode rpc` process per child, owned by the daemon.
//!
//! The daemon frames nothing of the conversation. It tracks residency from
//! three signals (`agent_start`, `agent_settled`, process exit) plus the
//! retention timer, and it moves JSONL between the extension and the child.

use crate::proto::{self, now_ms, EventKind, ProtoError, E_BAD_REQUEST, E_FORBIDDEN, E_NOT_FOUND};
use crate::task;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

const USER_DRIVER_MS: u64 = 10 * 60 * 1000;
const DECISION_TIMEOUT: Duration = Duration::from_secs(10 * 60);
mod claims;
pub mod session_migration;
mod start;
pub(crate) use claims::canonical;
pub use start::Conversation;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
/// What a child whose start was given up has to exit on its closed stdin.
const GIVE_UP_GRACE: Duration = Duration::from_secs(2);
/// Archive removals committed per hold of the hosted lock.
const ARCHIVE_COMMIT_BATCH: usize = 64;
/// Parked agents evicted per hold of the hosted lock.
const EVICT_BATCH: usize = 64;

#[derive(Clone)]
pub struct Hosted {
    inner: Arc<Mutex<Inner>>,
    notices: mpsc::UnboundedSender<Notice>,
}

pub struct Notice {
    pub parent_session: String,
    pub child_id: String,
    pub event: EventKind,
}

struct Inner {
    home: PathBuf,
    agents: HashMap<String, Agent>,
    by_file: HashMap<String, String>,
    /// The session file each connection named in its Hello. Session migration
    /// leaves these alone, and no child is started on one of another pi's.
    open_files: HashMap<u64, OpenFile>,
    /// The pi session of each connected extension.
    connected: HashMap<u64, String>,
    /// Parent sessions whose disconnect abort is waiting for reconnect.
    parent_close: HashMap<String, u64>,
    claims: claims::Claims,
    gate: crate::gc::Gate,
    /// Found while loading the records, until the daemon takes it.
    migration: Option<session_migration::Migration>,
}

struct OpenFile {
    /// Whether `file` is what the reported path leads to.
    sure: bool,
    /// Canonical.
    file: PathBuf,
    /// Reported by the hosted child whose conversation it is.
    by_child: bool,
}

struct Agent {
    child_id: String,
    parent_session: String,
    run_id: String,
    name: String,
    token: String,
    argv: Vec<String>,
    /// `session_file` of the last `agent_spawn`, for a respawn from here.
    named_file: Option<String>,
    cwd: String,
    env: HashMap<String, String>,
    residency: String,
    activity: String,
    driver: String,
    pid: u32,
    session_file: Option<String>,
    pi_session_id: Option<String>,
    cache_expires_at: Option<u64>,
    cache_lifetime_ms: Option<u64>,
    cache_tier: Option<String>,
    pi_version: Option<String>,
    idle_since: Option<u64>,
    /// An interactive pi has opened this session file. Outlives `driver`,
    /// which a restart resets; see [`claims`].
    claimed: bool,
    /// A turn got a reply, so pi has written the session file: its absence
    /// now is a loss. Never cleared (`last_settle` is, at every new turn).
    had_turn: bool,
    /// The interactive pis that hold it now, as `(connection, session id)`
    /// in the order they claimed it. `driver` is `external` while there is
    /// one.
    claimers: Vec<(u64, String)>,
    /// The parent a claim took the child from, to give it back to.
    claimed_from: Option<String>,
    /// This generation holds a conversation: it was started on a session
    /// file, a prompt was handed to it, or it has had a turn.
    holds: bool,
    /// The file the start of this generation is opening, in use until its
    /// process has named its own or the start has failed.
    pinned: Option<PathBuf>,
    last_user_ms: Option<u64>,
    user_spoke: bool,
    /// Prompts of a user that pi has not answered yet: one it takes is what
    /// attaches the user.
    user_input: HashSet<String>,
    /// Parked in a turn or while starting, and its process is not done yet.
    winding_down: bool,
    last_text: String,
    /// completed / aborted / failed; None while a turn is in flight.
    last_settle: Option<String>,
    child_conn: Option<u64>,
    watchers: HashSet<u64>,
    stdin: Option<mpsc::UnboundedSender<String>>,
    pending: HashMap<String, oneshot::Sender<Value>>,
    comms: HashMap<String, oneshot::Sender<String>>,
    stderr: String,
    /// Bumped on every spawn so a late reader from the previous process is ignored.
    generation: u64,
    park_scheduled: bool,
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
    last_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_settle: Option<String>,
    /// Orders eviction across restarts (see `gc::record_idle_since`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    idle_since: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    claimed: bool,
    /// `None`: written by a daemon that did not record it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    had_turn: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    claimed_from: Option<String>,
}

impl Hosted {
    pub fn new(home: PathBuf, notices: mpsc::UnboundedSender<Notice>) -> Self {
        let claims = claims::Claims::new(&home);
        let hosted = Hosted {
            inner: Arc::new(Mutex::new(Inner {
                claims,
                migration: None,
                home: home.clone(),
                agents: HashMap::new(),
                by_file: HashMap::new(),
                gate: Default::default(),
                open_files: HashMap::new(),
                connected: HashMap::new(),
                parent_close: HashMap::new(),
            })),
            notices,
        };
        hosted.load();
        hosted
    }

    /// The gate every removal and move passes.
    pub(crate) fn gate(&self) -> crate::gc::Gate {
        self.inner.lock().unwrap().gate.clone()
    }

    /// The session migration as discovered by the load, once.
    pub fn take_migration(&self) -> Option<session_migration::Migration> {
        self.inner.lock().unwrap().migration.take()
    }

    /// A warm child of `parent` with no process, for daemon tests.
    #[cfg(test)]
    pub(crate) fn insert_warm_for_test(&self, child_id: &str, parent: &str) {
        let mut a = Agent::new(child_id, parent, "r", child_id, "t", vec![], "/tmp".into());
        a.residency = "warm".into();
        self.inner.lock().unwrap().agents.insert(child_id.into(), a);
    }

    /// A warm, idle child of `parent` whose process is the returned channel,
    /// idle from now on.
    #[cfg(test)]
    pub(crate) fn insert_idle_for_test(
        &self,
        child_id: &str,
        parent: &str,
    ) -> mpsc::UnboundedReceiver<String> {
        let (stdin, sent) = mpsc::unbounded_channel();
        let mut a = Agent::new(child_id, parent, "r", child_id, "t", vec![], "/tmp".into());
        a.residency = "warm".into();
        a.activity = "idle".into();
        a.idle_since = Some(now_ms());
        a.stdin = Some(stdin);
        self.inner.lock().unwrap().agents.insert(child_id.into(), a);
        sent
    }

    /// Send `op` to the child of [`Hosted::insert_idle_for_test`] and have
    /// its process answer.
    #[cfg(test)]
    pub(crate) async fn answered_for_test(
        &self,
        sent: &mut mpsc::UnboundedReceiver<String>,
        child_id: &str,
        op: &str,
        source: &str,
        success: bool,
    ) -> Result<Value, ProtoError> {
        let asking = self.rpc(child_id, op, "hi", source, None, Conversation::Unsaid);
        let answering = async {
            let line: Value = serde_json::from_str(&sent.recv().await.unwrap()).unwrap();
            let response = json!({"type": "response", "id": line["id"], "success": success});
            self.on_line(child_id, 0, &response.to_string());
        };
        tokio::join!(asking, answering).0
    }

    /// An event from the process of a child of
    /// [`Hosted::insert_idle_for_test`].
    #[cfg(test)]
    pub(crate) fn event_for_test(&self, child_id: &str, kind: &str) {
        self.on_line(child_id, 0, &json!({ "type": kind }).to_string());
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

    /// How many children keep the daemon from idling out: those
    /// [`Hosted::warm_children`] lists.
    pub fn warm_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap()
            .agents
            .values()
            .filter(|a| a.is_live())
            .count()
    }

    /// A child in memory, warm or parked, with no process behind it.
    #[cfg(test)]
    pub(crate) fn set_warm(&self, child_id: &str, warm: bool) {
        let mut g = self.inner.lock().unwrap();
        let agent = g.agents.entry(child_id.into()).or_insert_with(|| {
            Agent::new(child_id, "gone", "r1", child_id, "t", vec![], "/".into())
        });
        agent.residency = if warm { "warm" } else { "parked" }.into();
        agent.activity = "idle".into();
    }

    /// IDs of all agents currently loaded in memory (kept during disk GC).
    pub fn all_ids(&self) -> HashSet<String> {
        self.inner.lock().unwrap().agents.keys().cloned().collect()
    }

    /// The hosted children that are live or being brought up, with their
    /// parent sessions, by child id: the warm ones, and any whose process
    /// still works after it was parked.
    pub fn warm_children(&self) -> Vec<(String, String)> {
        let mut warm: Vec<(String, String)> = self
            .inner
            .lock()
            .unwrap()
            .agents
            .values()
            .filter(|a| a.is_live())
            .map(|a| (a.child_id.clone(), a.parent_session.clone()))
            .collect();
        warm.sort();
        warm
    }

    /// Remove the scanned archives that nothing uses, judged now, under the
    /// lock that Hello, spawn and migration also hold: not claimed, not open
    /// in a connected pi, not named by a record in memory and not the file of
    /// a child in memory. They go to the trash for the caller to empty.
    ///
    /// At most `limit` are examined, whatever becomes of them; those claimed
    /// or of a child in memory by their name are passed over first, without a
    /// look at the disk. The claimed set is read once, and the lock is let go
    /// every `ARCHIVE_COMMIT_BATCH` files, so a Hello waits for one batch at
    /// most. What is claimed, opened or named meanwhile is seen at its batch.
    /// `Err` (the claimed set): nothing more is removed.
    pub fn commit_archive_removals(
        &self,
        candidates: &[PathBuf],
        retention_ms: u64,
        limit: usize,
    ) -> Result<usize, String> {
        let (claimed, archive, trash, children) = {
            let mut g = self.inner.lock().unwrap();
            let claimed = sync_claims(&mut g)?;
            let archive = canonical(&session_migration::archive_dir(&g.home));
            let trash = crate::gc::trash_dir(&g.home);
            let children: HashSet<String> = g.agents.keys().cloned().collect();
            (claimed, archive, trash, children)
        };
        let chosen: Vec<&PathBuf> = candidates
            .iter()
            .filter(|file| {
                let child = session_migration::child_id_of(file);
                !child.is_some_and(|id| children.contains(id))
                    && !file
                        .file_name()
                        .is_some_and(|n| claimed.contains(&archive.join(n)))
            })
            .take(limit)
            .collect();
        let mut removed = 0;
        if chosen.is_empty() {
            return Ok(removed);
        }
        std::fs::create_dir_all(&trash).map_err(|e| format!("{}: {e}", trash.display()))?;
        // What the records' files resolve to, looked up once each.
        let mut resolved: HashMap<PathBuf, PathBuf> = HashMap::new();
        for batch in chosen.chunks(ARCHIVE_COMMIT_BATCH) {
            let g = self.inner.lock().unwrap();
            let Some(_pass) = g.gate.pass() else {
                break;
            };
            if let Some(o) = g.open_files.values().find(|o| !o.sure) {
                return Err(format!(
                    "cannot tell what the open file {} leads to",
                    o.file.display()
                ));
            }
            let referenced: HashSet<PathBuf> = g
                .agents
                .values()
                .flat_map(|a| {
                    let recorded = a.session_file.as_deref().map(Path::new);
                    recorded.into_iter().chain(a.pinned.as_deref())
                })
                .map(|raw| match resolved.get(raw) {
                    Some(real) => real.clone(),
                    None => {
                        let real = canonical(raw);
                        resolved.insert(raw.to_path_buf(), real.clone());
                        real
                    }
                })
                .collect();
            let open: HashSet<&PathBuf> = g.open_files.values().map(|o| &o.file).collect();
            for &file in batch {
                let real = canonical(file);
                let in_use = g.claims.holds(&real)
                    || referenced.contains(&real)
                    || open.contains(&real)
                    || session_migration::child_id_of(file)
                        .is_some_and(|id| g.agents.contains_key(id));
                // Still what the scan saw: a regular file in the archive
                // itself, not a link or a directory by that name since.
                let own = std::fs::symlink_metadata(file).is_ok_and(|m| m.is_file())
                    && file.parent().is_some_and(|dir| canonical(dir) == archive);
                if in_use || !own || !crate::gc::archive_expired(file, retention_ms, now_ms()) {
                    continue;
                }
                let target = trash.join(format!("{}-{}.jsonl", now_ms(), fresh_token()));
                if std::fs::rename(file, target).is_ok() {
                    removed += 1;
                }
            }
        }
        Ok(removed)
    }

    /// Evict parked agents past `retention_ms`, then enforce the caps
    /// ([`over_parked`]). Returns the evicted child ids; their records and
    /// old prompts are already unlinked. The lock is let go every
    /// `EVICT_BATCH` agents. Cold subagent Pi session JSONL files under
    /// `agents/sessions/` are not touched.
    pub fn evict_parked_for_gc(
        &self,
        retention_ms: u64,
        max_parked: usize,
        max_per_session: usize,
        now: u64,
    ) -> Vec<String> {
        let mut evicted = Vec::new();
        loop {
            let mut g = self.inner.lock().unwrap();
            let gate = g.gate.clone();
            let Some(_pass) = gate.pass() else {
                return evicted;
            };
            let mut batch: Vec<String> = g
                .agents
                .values()
                .filter(|a| {
                    evictable(a, g.claims.durable)
                        && now.saturating_sub(a.idle_since.unwrap_or(now)) >= retention_ms
                })
                .map(|a| a.child_id.clone())
                .collect();
            batch.sort();
            if batch.is_empty() {
                batch = over_parked(&g, None, max_per_session, max_parked, now);
            }
            if batch.is_empty() {
                return evicted;
            }
            batch.truncate(EVICT_BATCH);
            remove_agents(&mut g, &batch);
            evicted.extend(batch);
        }
    }

    /// Trash the records the disk sweep chose, for the caller to empty. One
    /// now in memory, or changed since the scan, stays: every `persist` holds
    /// this lock. Returns the ids removed.
    pub fn commit_record_removals(&self, chosen: &[crate::gc::RecordRemoval]) -> Vec<String> {
        let mut removed = Vec::new();
        let trash = crate::gc::trash_dir(&self.inner.lock().unwrap().home);
        // Nowhere to move them to: they stay for a later sweep.
        if chosen.is_empty() || std::fs::create_dir_all(trash).is_err() {
            return removed;
        }
        for batch in chosen.chunks(EVICT_BATCH) {
            let g = self.inner.lock().unwrap();
            let Some(_pass) = g.gate.pass() else {
                break;
            };
            for record in batch {
                if !g.agents.contains_key(&record.id) && crate::gc::trash_record(&g.home, record) {
                    removed.push(record.id.clone());
                }
            }
        }
        removed
    }

    /// Enforce the caps right after `child_id` parked or its process exited.
    fn trim_after_park(&self, child_id: &str) {
        let (home, evicted) = {
            let mut g = self.inner.lock().unwrap();
            let gate = g.gate.clone();
            // Still over at the next park.
            let Some(_pass) = gate.pass() else {
                return;
            };
            let evicted = over_parked(
                &g,
                Some(child_id),
                crate::gc::MAX_PARKED_AGENTS_PER_SESSION,
                crate::gc::MAX_PARKED_AGENTS,
                now_ms(),
            );
            remove_agents(&mut g, &evicted);
            (g.home.clone(), evicted)
        };
        if !evicted.is_empty() {
            crate::lifecycle::log_line(
                &home,
                &format!(
                    "gc: removed {} parked agent(s) over cap: {}",
                    evicted.len(),
                    crate::gc::log_ids(&evicted)
                ),
            );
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

    /// Same-run siblings, including the caller. A hosted child uses this to address peers.
    pub fn peers(&self, child_id: &str) -> Vec<Value> {
        const MAX_PEERS: usize = 128;
        let g = self.inner.lock().unwrap();
        let Some(me) = g.agents.get(child_id) else {
            return Vec::new();
        };
        let parent = me.parent_session.clone();
        let run = me.run_id.clone();
        g.agents
            .values()
            .filter(|a| a.parent_session == parent && a.run_id == run)
            .take(MAX_PEERS)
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

    /// Interactive pi opened a parked session file: the daemon will not respawn it.
    pub fn claim_owner(
        &self,
        conn_id: u64,
        session_id: &str,
        session_file: Option<&str>,
    ) -> Option<String> {
        claim_locked(
            &mut self.inner.lock().unwrap(),
            conn_id,
            session_id,
            session_file?,
        )
    }

    /// A Hello's session file: registered as open and, unless the hosted child
    /// itself says so, claimed if it is a child's file. `claimant` (a user's
    /// pi) also takes the parked child. One hold of the lock, so no sweep or
    /// migration sees the one without the other.
    pub fn open_session(
        &self,
        conn_id: u64,
        session_file: &str,
        by_child: bool,
        claimant: Option<&str>,
    ) {
        let mut g = self.inner.lock().unwrap();
        let resolved = claims::resolve(Path::new(session_file));
        let sure = resolved.is_some();
        let file = resolved.unwrap_or_else(|| PathBuf::from(session_file));
        g.open_files.insert(
            conn_id,
            OpenFile {
                file,
                sure,
                by_child,
            },
        );
        if let Some(session_id) = claimant {
            claim_locked(&mut g, conn_id, session_id, session_file);
        }
        if !by_child {
            claim_child_file(&mut g, Path::new(session_file));
        }
    }

    /// The pi sessions of before a start or upgrade have had their time to
    /// reconnect: a claim on a file that is gone and not open may be dropped.
    pub fn prune_claims(&self) {
        self.inner.lock().unwrap().claims.prune = true;
    }

    /// The claimed session files, merged with the set on disk and saved.
    /// `Err`: no session file may be moved or deleted.
    pub fn claimed_files(&self) -> Result<std::collections::BTreeSet<PathBuf>, String> {
        sync_claims(&mut self.inner.lock().unwrap())
    }

    /// `agent_spawn`: the names are the request's own.
    #[allow(clippy::too_many_arguments)]
    pub async fn spawn(
        &self,
        parent_session: &str,
        child_id: &str,
        run_id: &str,
        name: &str,
        argv: Vec<String>,
        session_file: Option<String>,
        cwd: String,
        env: HashMap<String, String>,
        conversation: Conversation,
    ) -> Result<Value, ProtoError> {
        self.start(
            parent_session,
            child_id,
            run_id,
            name,
            argv,
            session_file,
            cwd,
            env,
            conversation,
            true,
        )
        .await
        .map(|(child, _)| child)
    }

    /// The only way a child's process is started. Returns the child and the
    /// generation that is, or was already, running it. `requested`: the names
    /// of a session file are this request's, not kept from an earlier one.
    #[allow(clippy::too_many_arguments)]
    async fn start(
        &self,
        parent_session: &str,
        child_id: &str,
        run_id: &str,
        name: &str,
        mut argv: Vec<String>,
        mut session_file: Option<String>,
        cwd: String,
        mut env: HashMap<String, String>,
        conversation: Conversation,
        requested: bool,
    ) -> Result<(Value, u64), ProtoError> {
        if argv.is_empty() || argv.iter().any(|a| a.is_empty()) {
            return Err(ProtoError::new(E_BAD_REQUEST, "agent argv is empty"));
        }
        let token = fresh_token();
        env.insert("PI_FAMULUS_CHILD_ID".into(), child_id.to_string());
        env.insert("PI_FAMULUS_CHILD_TOKEN".into(), token.clone());
        let (stdin_tx, stdin_rx) = mpsc::unbounded_channel::<String>();
        // One hold of the lock from the checks to the starting mark: nothing
        // is changed by a refused spawn, and no sweep or migration can move
        // the session file chosen here.
        let (start_argv, generation) = {
            let mut g = self.inner.lock().unwrap();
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
            }
            let record = record_of(&g, child_id);
            if record.as_ref().is_some_and(|r| r.run_id != run_id) {
                return Err(ProtoError::new(
                    E_FORBIDDEN,
                    format!("child {child_id} belongs to another run"),
                ));
            }
            let archive = session_migration::archive_dir(&g.home);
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
                    let names_a_file = session_file.as_deref().is_some_and(|f| !f.is_empty())
                        || session_migration::session_file_of(&argv).is_some();
                    if conversation == Conversation::Fresh && requested && names_a_file {
                        return Err(ProtoError::new(
                            E_BAD_REQUEST,
                            "a fresh conversation cannot name a session file",
                        ));
                    }
                    agent.admits(conversation, &archive)?;
                    return Ok((agent.public_json(), agent.generation));
                }
            }
            env.insert("PI_FAMULUS_HOME".into(), g.home.display().to_string());
            let recorded = record.as_ref().and_then(|r| r.session_file.as_deref());
            let had_turn = record.as_ref().is_some_and(|r| r.had_turn);
            let named = session_file.as_deref().filter(|f| !f.is_empty());
            let argv_named = session_migration::session_file_of(&argv);
            // Before anything is decided or dropped, and whether or not a
            // file is there yet: one file has one writer.
            for file in [recorded, named, argv_named.as_deref()]
                .into_iter()
                .flatten()
            {
                for place in start::places(&cwd, &archive, file) {
                    refuse_if_open(&g, child_id, &place)?;
                }
            }
            // A recorded name that holds no conversation is not kept by
            // whatever is started instead.
            let dropped = recorded.is_some_and(|r| {
                !matches!(start::find(&cwd, &archive, r), start::Presence::Holds(_))
            });
            let plan = start::decide(
                conversation,
                &start::Facts {
                    cwd: &cwd,
                    archive: &archive,
                    had_turn,
                    recorded,
                    named,
                    argv_named: argv_named.as_deref(),
                    requested,
                },
            )?;
            let start_argv =
                session_migration::session_argv(argv.clone(), &plan, &archive, child_id);
            let carried_file = recorded.filter(|_| !dropped).map(str::to_string);
            match &plan {
                start::Plan::Open {
                    instead_of: Some(asked),
                    ..
                } => crate::lifecycle::log_line(
                    &g.home,
                    &format!(
                        "{child_id}: the request named another session file ({asked}); opening the recorded one"
                    ),
                ),
                start::Plan::Launch { lost: true } => {
                    crate::lifecycle::log_line(
                        &g.home,
                        &format!(
                            "{child_id} never replied and has no session file; starting it anew"
                        ),
                    );
                    // A restart from what is kept here must not find the
                    // lost names.
                    session_file = None;
                    argv = start_argv.clone();
                }
                _ => {}
            }
            let generation = g
                .agents
                .get(child_id)
                .map(|a| a.generation + 1)
                .unwrap_or(1);
            // For a child built from its record: the persists that follow
            // must not write less than it says, even if pi exits before it
            // names its file. A claim is kept, not released: it spares the
            // file from GC and, as for a child in memory, blocks no start
            // once the pi that made it is gone.
            let claimed = record.as_ref().is_some_and(|r| r.claimed);
            if let Some(file) = carried_file.as_ref() {
                if !g.agents.contains_key(child_id) {
                    g.by_file.insert(file.clone(), child_id.to_string());
                }
            }
            if dropped {
                let lost = g
                    .agents
                    .get_mut(child_id)
                    .and_then(|a| a.session_file.take());
                if let Some(lost) = lost {
                    g.by_file.remove(&lost);
                }
            }
            let agent = g.agents.entry(child_id.to_string()).or_insert_with(|| {
                let mut agent = Agent::new(
                    child_id,
                    parent_session,
                    run_id,
                    name,
                    &token,
                    argv.clone(),
                    cwd.clone(),
                );
                agent.had_turn = had_turn;
                agent.claimed = claimed;
                agent.session_file = carried_file;
                agent
            });
            // The process being replaced will never answer what it was sent.
            for (_, tx) in agent.pending.drain() {
                let _ = tx.send(json!({"success": false, "error": "process replaced"}));
            }
            agent.parent_session = parent_session.to_string();
            agent.claimed_from = None;
            agent.run_id = run_id.to_string();
            agent.name = name.to_string();
            agent.token = token;
            agent.argv = argv;
            agent.named_file = session_file;
            agent.cwd = cwd.clone();
            agent.env = env.clone();
            agent.residency = "warm".into();
            agent.activity = "starting".into();
            agent.generation = generation;
            agent.holds = matches!(plan, start::Plan::Open { .. });
            agent.pinned = match &plan {
                start::Plan::Open { file, .. } => Some(Path::new(&cwd).join(file)),
                start::Plan::Launch { .. } => None,
            };
            agent.stdin = Some(stdin_tx);
            agent.park_scheduled = false;
            agent.winding_down = false;
            agent.idle_since = None;
            (start_argv, generation)
        };
        // Whatever follows an await is done to the generation started here,
        // or not at all: the child may have been parked, claimed or started
        // again meanwhile.
        let proc = spawn_rpc(&start_argv, &cwd, &env).await.map_err(|e| {
            self.unpin(child_id, generation);
            self.mark_failed(child_id, generation, &e.to_string());
            // Parked meanwhile: there is no process to wait for.
            if let Some(agent) = self.inner.lock().unwrap().agents.get_mut(child_id) {
                agent.winding_down &= agent.generation != generation;
            }
            ProtoError::new(crate::proto::E_INTERNAL, format!("spawn failed: {e}"))
        })?;
        {
            let mut g = self.inner.lock().unwrap();
            if let Some(agent) = warm_at(&mut g, child_id, generation) {
                agent.pid = proc.pid;
            }
        }
        let give_up = self.pump(
            child_id.to_string(),
            generation,
            proc.stdout,
            proc.stderr,
            proc.stdin,
            stdin_rx,
            proc.child,
            #[cfg(unix)]
            proc.status_read,
        );
        let asked = Some((generation, Conversation::Unsaid));
        let state = match self
            .rpc_ready(child_id, "get_state", "", "daemon", None, asked)
            .await
        {
            Ok(v) => v,
            Err(e) => {
                self.unpin(child_id, generation);
                // Marked failed, it goes now. Parked, replaced or claimed
                // meanwhile, it was told to exit by its closed stdin.
                // deferred: a child that answered its first state request and then ignores its closed stdin, and one whose start is cancelled by an upgrade | impact: a hung pi process stays until the daemon exits, and a child parked in a turn keeps it from idling out | trigger: a report of pi processes left behind
                let failed = self.mark_failed(child_id, generation, &e.message);
                let grace = failed.map_or(GIVE_UP_GRACE, |_| Duration::ZERO);
                let _ = give_up.send(grace);
                return Err(e);
            }
        };
        {
            let mut g = self.inner.lock().unwrap();
            let home = g.home.clone();
            let g = &mut *g;
            if let Some(agent) = g
                .agents
                .get_mut(child_id)
                .filter(|a| a.generation == generation)
            {
                if let Some(file) = state.get("sessionFile").and_then(|v| v.as_str()) {
                    if let Some(old) = agent.session_file.replace(file.to_string()) {
                        g.by_file.remove(&old);
                    }
                    g.by_file.insert(file.to_string(), child_id.to_string());
                    agent.persist(&home);
                }
                agent.pinned = None;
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
            }
        }
        self.emit_state(child_id);
        let g = self.inner.lock().unwrap();
        g.agents
            .get(child_id)
            .map(|a| (a.public_json(), generation))
            .ok_or_else(|| ProtoError::new(E_NOT_FOUND, "child vanished"))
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
        let conversation = if puts_content(op) {
            conversation
        } else {
            Conversation::Unsaid
        };
        let generation = self.ensure_warm(child_id, conversation).await?;
        let assumed = (conversation != Conversation::Unsaid).then_some((generation, conversation));
        self.rpc_ready(child_id, op, text, source, since, assumed)
            .await
    }

    async fn rpc_ready(
        &self,
        child_id: &str,
        op: &str,
        text: &str,
        source: &str,
        since: Option<&str>,
        // What the input assumes, of the generation that was found or made
        // ready for it.
        assumed: Option<(u64, Conversation)>,
    ) -> Result<Value, ProtoError> {
        let id = format!("in_{}", fresh_token());
        let line = rpc_line(&id, op, text, since);
        let (tx, rx) = oneshot::channel();
        {
            let mut g = self.inner.lock().unwrap();
            let archive = session_migration::archive_dir(&g.home);
            let agent = g
                .agents
                .get_mut(child_id)
                .ok_or_else(|| ProtoError::new(E_NOT_FOUND, "unknown child"))?;
            // Under the hold that enqueues: a park and respawn, or a turn,
            // may have come since the child was made ready.
            if let Some((generation, conversation)) = assumed {
                if agent.generation != generation {
                    return Err(ProtoError::new(
                        crate::proto::E_INTERNAL,
                        "the child was restarted while the input was on its way; nothing was sent",
                    ));
                }
                agent.admits(conversation, &archive)?;
            }
            let stdin = agent
                .stdin
                .clone()
                .ok_or_else(|| ProtoError::new(crate::proto::E_INTERNAL, "child has no stdin"))?;
            agent.pending.insert(id.clone(), tx);
            if stdin.send(line).is_err() {
                agent.pending.remove(&id);
                return Err(ProtoError::new(
                    crate::proto::E_INTERNAL,
                    "child stdin closed",
                ));
            }
            agent.holds |= puts_content(op);
            // A look at a child, or an abort, attaches nobody. A prompt does
            // once pi takes it (`on_line`); until then, and if it never
            // starts a turn, the idle clock runs from here.
            if source == "user" && puts_content(op) {
                agent.user_input.insert(id.clone());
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
            _ => {
                if let Some(agent) = self.inner.lock().unwrap().agents.get_mut(child_id) {
                    agent.pending.remove(&id);
                }
                Err(ProtoError::new(
                    crate::proto::E_INTERNAL,
                    "hosted pi did not answer",
                ))
            }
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

    /// An extension of pi session `session_id` is on `conn_id`.
    pub fn session_connected(&self, conn_id: u64, session_id: &str) {
        let mut g = self.inner.lock().unwrap();
        g.connected.insert(conn_id, session_id.to_string());
    }

    /// `session_file` is open on `conn_id`, claiming nothing.
    pub fn session_opened(&self, conn_id: u64, session_file: &str) {
        self.open_session(conn_id, session_file, true, None);
    }

    pub fn drop_conn(&self, conn_id: u64) {
        let mut released = Vec::new();
        {
            let mut g = self.inner.lock().unwrap();
            g.open_files.remove(&conn_id);
            g.connected.remove(&conn_id);
            let home = g.home.clone();
            for agent in g.agents.values_mut() {
                agent.watchers.remove(&conn_id);
                if agent.child_conn == Some(conn_id) {
                    agent.child_conn = None;
                }
                let claimers = agent.claimers.len();
                agent.claimers.retain(|(conn, _)| *conn != conn_id);
                if agent.claimers.len() == claimers {
                    continue;
                }
                // The claim on the file stays. The child is the latest
                // remaining claimer's, or else its parent's again.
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
                        agent.idle_since = Some(now_ms());
                    }
                }
                agent.persist(&home);
                released.push(agent.child_id.clone());
            }
        }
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
        });
        let _ = child_conn;
        match tokio::time::timeout(DECISION_TIMEOUT, rx).await {
            Ok(Ok(reply)) => Ok(reply),
            _ => {
                if let Some(agent) = self.inner.lock().unwrap().agents.get_mut(child_id) {
                    agent.comms.remove(request_id);
                }
                Ok(
                    "Supervisor did not respond within 10 minutes; decide yourself and continue."
                        .into(),
                )
            }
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
        let pid = {
            let g = self.inner.lock().unwrap();
            g.agents
                .get(child_id)
                .ok_or_else(|| ProtoError::new(E_NOT_FOUND, "unknown child"))?
                .pid
        };
        if pid != 0 {
            self.rpc_nowait(child_id, "abort");
        }
        self.park_inner(child_id, "takeover")?;
        wait_pid_gone(pid).await;
        Ok(())
    }

    pub fn on_parent_closed(&self, parent_session: &str) {
        let ids: Vec<String> = {
            let g = self.inner.lock().unwrap();
            g.agents
                .iter()
                .filter(|(_, a)| a.parent_session == parent_session && a.activity == "running")
                .map(|(id, _)| id.clone())
                .collect()
        };
        for id in ids {
            self.rpc_nowait(&id, "abort");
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
                    return Ok(agent.generation);
                }
                if agent.parent_session_claimed_externally() {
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
                    agent.named_file.clone(),
                    agent.cwd.clone(),
                    agent.env.clone(),
                    agent.run_id.clone(),
                    agent.name.clone(),
                    agent.parent_session.clone(),
                )
            };
            let (argv, named, cwd, env, run_id, name, parent) = snapshot;
            self.start(
                &parent,
                &child_id,
                &run_id,
                &name,
                argv,
                named,
                cwd,
                env,
                conversation,
                false,
            )
            .await
            .map(|(_, generation)| generation)
        }
    }

    fn park_inner(&self, child_id: &str, reason: &str) -> Result<(), ProtoError> {
        let (parent, name, detached) = {
            let mut g = self.inner.lock().unwrap();
            let home = g.home.clone();
            let agent = g
                .agents
                .get_mut(child_id)
                .ok_or_else(|| ProtoError::new(E_NOT_FOUND, "unknown child"))?;
            agent.park_scheduled = true;
            agent.stdin.take();
            agent.residency = "parked".into();
            if agent.activity == "running" || agent.activity == "starting" {
                agent.activity = "idle".into();
                // deferred: a child parked in a turn whose process then hangs | impact: the daemon does not idle out until that process exits | trigger: a report of a daemon staying up with every child parked
                agent.winding_down = true;
            }
            let detached = agent.end_attachment();
            agent.idle_since = Some(now_ms());
            agent.persist(&home);
            (agent.parent_session.clone(), agent.name.clone(), detached)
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
        self.send_detach(detached);
        self.trim_after_park(child_id);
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
            // No claim to spare here: input reaches no claimed child.
            let notice = agent.end_attachment();
            agent.user_spoke = false;
            if !matches!(agent.activity.as_str(), "running" | "starting") {
                agent.idle_since.get_or_insert_with(now_ms);
            }
            notice
        };
        self.emit_state(child_id);
        self.send_detach(notice);
    }

    /// The `agent_detach` of an attachment [`Agent::end_attachment`] ended.
    fn send_detach(&self, notice: Option<Notice>) {
        if let Some(notice) = notice {
            self.send_notice(notice);
        }
    }

    fn rpc_nowait(&self, child_id: &str, op: &str) {
        let id = format!("in_{}", fresh_token());
        let line = rpc_line(&id, op, "", None);
        if let Some(agent) = self.inner.lock().unwrap().agents.get(child_id) {
            if let Some(stdin) = &agent.stdin {
                let _ = stdin.send(line);
            }
        }
    }

    /// The start of `generation` failed. Nothing is marked, and `None`
    /// returned, once the child is no longer warm on that generation;
    /// otherwise its process id, 0 when that process has exited.
    fn mark_failed(&self, child_id: &str, generation: u64, error: &str) -> Option<u32> {
        let mut g = self.inner.lock().unwrap();
        let agent = warm_at(&mut g, child_id, generation)?;
        agent.activity = "failed".into();
        agent.residency = "none".into();
        agent.last_settle = Some("failed".into());
        agent.stderr = error.to_string();
        agent.stdin.take();
        agent.hand_back_to_parent();
        // Retention counts from the failure (`spawn` cleared the stamp).
        agent.idle_since = Some(now_ms());
        Some(agent.pid)
    }

    /// The start of `generation` is over without a child to hold its file.
    fn unpin(&self, child_id: &str, generation: u64) {
        let mut g = self.inner.lock().unwrap();
        if let Some(agent) = g.agents.get_mut(child_id) {
            if agent.generation == generation {
                agent.pinned = None;
            }
        }
    }

    fn emit_state(&self, child_id: &str) {
        let g = self.inner.lock().unwrap();
        if let Some(agent) = g.agents.get(child_id) {
            let event = agent.state_event();
            let parent = agent.parent_session.clone();
            drop(g);
            self.send_notice(Notice {
                parent_session: parent,
                child_id: child_id.to_string(),
                event,
            });
        }
    }

    fn send_notice(&self, notice: Notice) {
        let _ = self.notices.send(notice);
    }

    #[allow(clippy::too_many_arguments)]
    fn pump(
        &self,
        child_id: String,
        generation: u64,
        stdout: tokio::process::ChildStdout,
        stderr: tokio::process::ChildStderr,
        mut stdin: tokio::process::ChildStdin,
        mut rx: mpsc::UnboundedReceiver<String>,
        mut child: tokio::process::Child,
        #[cfg(unix)] status_read: std::os::fd::OwnedFd,
        // Sent: the process is to be gone within that long. It is signalled
        // only by the task that reaps it, so never once its pid is free.
    ) -> oneshot::Sender<Duration> {
        let hosted = self.clone();
        let out_id = child_id.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                hosted.on_line(&out_id, generation, &line);
            }
        });
        let hosted_err = self.clone();
        let err_id = child_id.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                hosted_err.push_stderr(&err_id, generation, &line);
            }
        });
        let hosted_in = self.clone();
        let in_id = child_id.clone();
        tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                if hosted_in.generation_of(&in_id) != Some(generation) {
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
        let (give_up, given_up) = oneshot::channel();
        tokio::spawn(async move {
            #[cfg(unix)]
            let _keep_status_read = status_read;
            let status = tokio::select! {
                status = child.wait() => status,
                // A start that succeeds drops the sender.
                Ok(grace) = given_up => match tokio::time::timeout(grace, child.wait()).await {
                    Ok(status) => status,
                    Err(_) => {
                        // Its own process group: the runner leads it.
                        if let Some(pid) = child.id() {
                            let _ = task::signal_group(pid, task::SIGKILL);
                        }
                        child.wait().await
                    }
                },
            };
            hosted_wait.on_exit(&child_id, generation, status.ok().and_then(|s| s.code()));
        });
        give_up
    }

    fn generation_of(&self, child_id: &str) -> Option<u64> {
        self.inner
            .lock()
            .unwrap()
            .agents
            .get(child_id)
            .map(|a| a.generation)
    }

    fn on_line(&self, child_id: &str, generation: u64, line: &str) {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let mut completed: Option<oneshot::Sender<Value>> = None;
        #[allow(unused_assignments)]
        let mut parent = None;
        let mut forward = false;
        let mut ui_cancel: Option<String> = None;
        let mut capped = Vec::new();
        let mut persist_settle = false;
        let mut attached = false;
        {
            let mut g = self.inner.lock().unwrap();
            let Some(agent) = g.agents.get_mut(child_id) else {
                return;
            };
            if agent.generation != generation {
                return;
            }
            parent = Some(agent.parent_session.clone());
            let typ = value.get("type").and_then(|t| t.as_str()).unwrap_or("");
            if typ == "response" {
                if let Some(id) = value.get("id").and_then(|i| i.as_str()) {
                    completed = agent.pending.remove(id);
                    let taken = value.get("success").and_then(|s| s.as_bool()) != Some(false);
                    // Not a child that was parked, or claimed, meanwhile.
                    if agent.user_input.remove(id)
                        && taken
                        && agent.residency == "warm"
                        && agent.stdin.is_some()
                    {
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
                        agent.holds = true;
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
                        agent.had_turn |= aborted == Some(false);
                        agent.idle_since = Some(now_ms());
                        persist_settle = true;
                        capped = over_cap_ids(&g);
                    }
                    "message_end" => {
                        // pi creates the file at the first reply: record it
                        // now, in case the turn never settles.
                        if !agent.had_turn && value["message"]["role"] == "assistant" {
                            agent.had_turn = true;
                            persist_settle = true;
                        }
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
            let _ = self.ui_response(child_id, &rpc_id, &json!({"cancelled": true}), true);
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
            });
            self.emit_state(child_id);
        }
    }

    fn push_stderr(&self, child_id: &str, generation: u64, line: &str) {
        let mut g = self.inner.lock().unwrap();
        if let Some(agent) = g.agents.get_mut(child_id) {
            if agent.generation == generation {
                agent.stderr.push_str(line);
                agent.stderr.push('\n');
                if agent.stderr.len() > 4000 {
                    let mut cut = agent.stderr.len() - 4000;
                    while cut < agent.stderr.len() && !agent.stderr.is_char_boundary(cut) {
                        cut += 1;
                    }
                    agent.stderr = agent.stderr.split_off(cut);
                }
            }
        }
    }

    fn on_exit(&self, child_id: &str, generation: u64, code: Option<i32>) {
        let mut failed = false;
        let (parent, detached) = {
            let mut g = self.inner.lock().unwrap();
            let home = g.home.clone();
            let Some(agent) = g.agents.get_mut(child_id) else {
                return;
            };
            if agent.generation != generation {
                return;
            }
            agent.stdin.take();
            agent.pid = 0;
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
            let detached = agent.end_attachment();
            agent.idle_since = Some(now_ms());
            for (_, tx) in agent.pending.drain() {
                let _ = tx.send(json!({"success": false, "error": "process exited"}));
            }
            for (_, tx) in agent.comms.drain() {
                let _ = tx.send("Hosted child exited before supervisor replied.".into());
            }
            agent.persist(&home);
            (parent, detached)
        };
        self.send_detach(detached);
        if failed {
            let err = self
                .inner
                .lock()
                .unwrap()
                .agents
                .get(child_id)
                .map(|a| a.stderr.clone())
                .unwrap_or_default();
            let home = self.inner.lock().unwrap().home.clone();
            crate::events::emit(
                &home,
                Some(&parent),
                "agent.exit",
                Some(child_id),
                json!({ "error": err, "exit_code": code }),
            );
        }
        self.emit_state(child_id);
        self.trim_after_park(child_id);
    }

    // deferred: telling an unreadable record from none where records are loaded, and where the migration looks for directories | impact: a child whose record cannot be read at start is not listed, and nothing keeps its session file from the archive sweep once past `subagentSessionRetention` | trigger: a report of a child or its conversation gone after a permission or I/O error under `agents/`
    fn load(&self) {
        let home = self.inner.lock().unwrap().home.clone();
        let dir = home.join("agents");
        let entries = std::fs::read_dir(&dir).into_iter().flatten();
        let mut named: Vec<PathBuf> = Vec::new();
        let retention_ms = crate::gc::parked_agent_retention_ms(&home)
            .unwrap_or(crate::gc::DEFAULT_PARKED_AGENT_RETENTION_MS);
        let now = now_ms();
        // Only what the parked caps keep is loaded, judged over every record
        // at once; agent GC deletes the rest, and the expired, with the same
        // selection (`run_agent_gc`).
        let parsed: Vec<(u64, Option<SystemTime>, DiskAgent)> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    return None;
                }
                let bytes = std::fs::read(&path).ok()?;
                let Ok(disk) = serde_json::from_slice::<DiskAgent>(&bytes) else {
                    named.extend(session_migration::recorded_file(&bytes));
                    return None;
                };
                named.extend(disk.session_file.as_deref().map(PathBuf::from));
                let written = entry.metadata().ok().and_then(|m| m.modified().ok());
                let mtime = written
                    .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                Some((disk.idle_since.unwrap_or(mtime), written, disk))
            })
            .collect();
        // Before anything can evict or move, and before the daemon accepts: a
        // claim outlives its record, and the records name the directories.
        {
            let found = session_migration::Migration::from_session_files(&home, named.into_iter());
            self.inner.lock().unwrap().migration = Some(found);
        }
        {
            let archive = session_migration::archive_dir(&home);
            let mut g = self.inner.lock().unwrap();
            for (_, _, disk) in &parsed {
                // Records claimed by an earlier daemon carry only the driver.
                if disk.claimed || disk.driver == "external" {
                    if let Some(file) = disk.session_file.as_deref() {
                        let moved = session_migration::repointed(&archive, file);
                        g.claims.add(Path::new(moved.as_deref().unwrap_or(file)));
                    }
                }
            }
            if let Err(e) = sync_claims(&mut g) {
                crate::lifecycle::log_line(&home, &format!("claimed sessions not saved: {e}"));
            }
        }
        // `given_back`: the file's mtime, for a record whose parent changes
        // here.
        let records: Vec<_> = parsed
            .into_iter()
            .filter_map(|(idle_since, written, mut disk)| {
                // No claimer survives a restart.
                let returned = disk.claimed_from.take();
                let given_back = returned.as_ref().and(written);
                let dirty = returned.is_some()
                    || disk.residency != "parked"
                    || disk.activity != "idle"
                    || disk.driver != "parent";
                if let Some(parent) = returned {
                    disk.parent_session = parent;
                }
                let expired = idle_since > 0 && now.saturating_sub(idle_since) >= retention_ms;
                (dirty || !expired).then_some((idle_since, dirty, given_back, disk))
            })
            .collect();
        let stamps = records
            .iter()
            .map(|(idle_since, _, _, disk)| crate::gc::ParkedStamp {
                idle_since: *idle_since,
                child_id: disk.child_id.clone(),
                parent: Some(disk.parent_session.clone()),
                held: false,
            })
            .collect();
        let over: HashSet<String> = crate::gc::over_parked_caps(
            stamps,
            crate::gc::MAX_PARKED_AGENTS_PER_SESSION,
            crate::gc::MAX_PARKED_AGENTS,
        )
        .into_iter()
        .collect();
        for (idle_since, dirty, given_back, disk) in records {
            // Over the caps: not loaded, and agent GC deletes it. A parent
            // given back is written first, for the disk selection to group by.
            let loaded = !over.contains(&disk.child_id);
            if !loaded && given_back.is_none() {
                continue;
            }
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
            let moved = disk.session_file.as_deref().and_then(|f| {
                session_migration::repointed(&session_migration::archive_dir(&home), f)
            });
            let dirty = dirty || moved.is_some();
            agent.session_file = moved.or(disk.session_file);
            agent.pi_session_id = disk.pi_session_id;
            agent.cache_expires_at = disk.cache_expires_at;
            agent.cache_lifetime_ms = disk.cache_lifetime_ms;
            agent.pi_version = disk.pi_version;
            agent.last_text =
                proto::truncate_utf8_bytes(&disk.last_text, proto::MAX_LAST_TEXT_BYTES);
            agent.last_settle = disk.last_settle;
            agent.driver = "parent".into();
            // Records claimed by an earlier daemon carry only the driver.
            agent.claimed = disk.claimed || disk.driver == "external";
            // Older records only hint at it.
            agent.had_turn = disk.had_turn.unwrap_or_else(|| {
                agent.last_settle.is_some()
                    || !agent.last_text.is_empty()
                    || agent.cache_expires_at.is_some()
            });
            agent.idle_since = Some(if idle_since > 0 { idle_since } else { now });
            // Only rewrite on disk when state actually changed (e.g. a crashed
            // daemon left residency == "warm"); avoids rewriting thousands of
            // unchanged parked files on every handover/startup.
            if dirty {
                agent.persist(&home);
            }
            if !loaded {
                // Not a new write: the sweep leaves those alone.
                let path = home.join("agents").join(format!("{}.json", agent.child_id));
                let file = std::fs::File::options().write(true).open(path);
                if let (Ok(file), Some(written)) = (file, given_back) {
                    let _ = file.set_modified(written);
                }
                continue;
            }
            let mut g = self.inner.lock().unwrap();
            if let Some(file) = agent.session_file.clone() {
                g.by_file.insert(file, agent.child_id.clone());
            }
            g.agents.insert(agent.child_id.clone(), agent);
        }
    }
}

/// Drop agents from memory and unlink their record and old prompt. Under the
/// hosted lock, so a record re-created for the same id (every `persist` holds
/// it) cannot be unlinked afterwards.
fn remove_agents(g: &mut Inner, ids: &[String]) {
    let dir = g.home.join("agents");
    for id in ids {
        let Some(agent) = g.agents.remove(id) else {
            continue;
        };
        if let Some(file) = agent.session_file {
            if g.by_file.get(&file) == Some(id) {
                g.by_file.remove(&file);
            }
        }
        let _ = std::fs::remove_file(dir.join(format!("{id}.json")));
        let prompt = dir.join("prompts").join(format!("{id}.md"));
        if crate::gc::prompt_is_old(&prompt, now_ms()) {
            let _ = std::fs::remove_file(prompt);
        }
    }
}

/// Which agents GC may evict are over the parked caps
/// ([`crate::gc::over_parked_caps`]). `keep` (the child that just parked) is
/// counted, not picked.
fn over_parked(
    g: &Inner,
    keep: Option<&str>,
    max_per_session: usize,
    max_parked: usize,
    now: u64,
) -> Vec<String> {
    let parked = g
        .agents
        .values()
        .filter(|a| evictable(a, g.claims.durable))
        .map(|a| crate::gc::ParkedStamp {
            idle_since: a.idle_since.unwrap_or(now),
            child_id: a.child_id.clone(),
            parent: Some(a.parent_session.clone()),
            held: keep == Some(a.child_id.as_str()),
        })
        .collect();
    crate::gc::over_parked_caps(parked, max_per_session, max_parked)
}

/// GC may drop this agent and its record. One whose claim is not yet in the
/// claimed set is the only copy of it.
fn evictable(a: &Agent, claims_durable: bool) -> bool {
    !a.protected_from_gc() && (claims_durable || !a.claimed)
}

/// `child_id` while it is still warm on `generation`.
fn warm_at<'a>(g: &'a mut Inner, child_id: &str, generation: u64) -> Option<&'a mut Agent> {
    g.agents
        .get_mut(child_id)
        .filter(|a| a.generation == generation && a.residency == "warm")
}

/// What a spawn must know of the daemon's control record of a child.
struct Recorded {
    run_id: String,
    session_file: Option<String>,
    had_turn: bool,
    claimed: bool,
}

/// The control record of `child_id`, loaded or not.
fn record_of(g: &Inner, child_id: &str) -> Option<Recorded> {
    if let Some(a) = g.agents.get(child_id) {
        return Some(Recorded {
            run_id: a.run_id.clone(),
            session_file: a.session_file.clone(),
            had_turn: a.had_turn,
            claimed: a.claimed,
        });
    }
    let path = g.home.join("agents").join(format!("{child_id}.json"));
    let disk: DiskAgent = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    Some(Recorded {
        had_turn: disk.had_turn.unwrap_or_else(|| {
            disk.last_settle.is_some()
                || !disk.last_text.is_empty()
                || disk.cache_expires_at.is_some()
        }),
        // Records claimed by an earlier daemon carry only the driver.
        claimed: disk.claimed || disk.driver == "external",
        run_id: disk.run_id,
        session_file: disk.session_file,
    })
}

/// The child whose record names `file`, however either spells it.
fn child_by_file(g: &Inner, file: &str) -> Option<String> {
    if let Some(id) = g.by_file.get(file) {
        return Some(id.clone());
    }
    let real = canonical(Path::new(file));
    // Compared as a claim is: either may be a link, under any name.
    g.by_file
        .iter()
        .find(|(f, _)| canonical(Path::new(f)) == real)
        .map(|(_, id)| id.clone())
}

/// [`Claims::sync`] against what connected pis have open now.
///
/// [`Claims::sync`]: claims::Claims::sync
fn sync_claims(g: &mut Inner) -> Result<std::collections::BTreeSet<PathBuf>, String> {
    let open = g
        .open_files
        .values()
        .filter(|o| !o.by_child)
        .map(|o| o.file.as_path())
        .collect();
    // Dropping a claim of a file that is gone is a removal too: with the
    // connections closed, `open` says nothing.
    let gate = g.gate.clone();
    let pass = gate.pass();
    let prune = g.claims.prune;
    g.claims.prune = prune && pass.is_some();
    let synced = g.claims.sync(&open);
    g.claims.prune = prune;
    match g.open_files.values().find(|o| !o.sure) {
        Some(o) => Err(format!(
            "cannot tell what the open file {} leads to",
            o.file.display()
        )),
        None => synced,
    }
}

/// Refuse to start `child_id` on a session file that a connected pi session,
/// other than a hosted child, has open.
fn refuse_if_open(g: &Inner, child_id: &str, wanted: &Path) -> Result<(), ProtoError> {
    let real = canonical(wanted);
    let Some((conn, _)) = g
        .open_files
        .iter()
        .find(|(_, open)| !open.by_child && open.file == real)
    else {
        return Ok(());
    };
    let holder = g.connected.get(conn).cloned().unwrap_or_default();
    Err(ProtoError::new(
        E_FORBIDDEN,
        format!(
            "the session file of {child_id} is open in pi session {holder}; close it there first"
        ),
    ))
}

/// Someone other than the child opened a child's session file, record or no
/// record: the file is theirs from now on.
fn claim_child_file(g: &mut Inner, file: &Path) {
    // Under either name: a symlink to a child's file is that file, and the
    // claim is kept by what it resolves to.
    let real = canonical(file);
    if !session_migration::is_child_session(&g.home, file)
        && !session_migration::is_child_session(&g.home, &real)
    {
        return;
    }
    g.claims.add(&real);
    if let Err(e) = sync_claims(g) {
        crate::lifecycle::log_line(&g.home, &format!("claimed sessions not saved: {e}"));
    }
}

fn claim_locked(g: &mut Inner, conn_id: u64, session_id: &str, file: &str) -> Option<String> {
    let id = child_by_file(g, file)
        .filter(|id| g.agents.get(id).is_some_and(|a| a.residency == "parked"))?;
    let home = g.home.clone();
    let agent = g.agents.get_mut(&id)?;
    if agent.claimed_from.is_none() {
        agent.claimed_from = Some(agent.parent_session.clone());
    }
    agent.parent_session = session_id.to_string();
    agent.driver = "external".into();
    agent.claimed = true;
    agent.claimers.retain(|(conn, _)| *conn != conn_id);
    agent.claimers.push((conn_id, session_id.to_string()));
    agent.persist(&home);
    g.claims.add(Path::new(file));
    if let Err(e) = sync_claims(g) {
        crate::lifecycle::log_line(&home, &format!("claimed sessions not saved: {e}"));
    }
    Some(id)
}

fn over_cap_ids(g: &Inner) -> Vec<String> {
    let limits = limits_of(&g.home);
    let mut idle: Vec<(String, u64)> = g
        .agents
        .values()
        .filter(|a| a.residency == "warm" && a.activity != "running" && a.activity != "starting")
        .map(|a| (a.child_id.clone(), a.idle_since.unwrap_or_else(now_ms)))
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
    session_file.and_then(|f| child_by_file(g, f))
}

async fn wait_pid_gone(pid: u32) {
    if pid == 0 || !task::pid_alive(pid) {
        return;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while task::pid_alive(pid) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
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
            named_file: None,
            cwd,
            env: HashMap::new(),
            residency: "none".into(),
            activity: "starting".into(),
            driver: "parent".into(),
            pid: 0,
            session_file: None,
            pi_session_id: None,
            cache_expires_at: None,
            cache_lifetime_ms: None,
            cache_tier: None,
            pi_version: None,
            idle_since: None,
            claimed: false,
            had_turn: false,
            claimers: Vec::new(),
            claimed_from: None,
            holds: false,
            pinned: None,
            last_user_ms: None,
            user_spoke: false,
            user_input: HashSet::new(),
            winding_down: false,
            last_text: String::new(),
            last_settle: None,
            child_conn: None,
            watchers: HashSet::new(),
            stdin: None,
            pending: HashMap::new(),
            comms: HashMap::new(),
            stderr: String::new(),
            generation: 0,
            park_scheduled: false,
        }
    }

    /// Warm or being brought up, or parked with a process still at work.
    fn is_live(&self) -> bool {
        self.residency == "warm"
            || matches!(self.activity.as_str(), "running" | "starting")
            || self.winding_down
    }

    /// Live (warm, running, starting) or in a user's hands: attached and
    /// typing (`user`), or opened by an interactive pi (`external`).
    fn protected_from_gc(&self) -> bool {
        self.residency == "warm"
            || matches!(self.activity.as_str(), "running" | "starting")
            || matches!(self.driver.as_str(), "user" | "external")
    }

    /// Whether this process may be given a prompt that assumes `conversation`.
    fn admits(&self, conversation: Conversation, archive: &Path) -> Result<(), ProtoError> {
        match conversation {
            Conversation::Unsaid => Ok(()),
            Conversation::Required if self.holds => Ok(()),
            Conversation::Required => Err(ProtoError::new(
                crate::proto::E_NO_SESSION,
                "the child has no conversation: its process has been given nothing yet",
            )),
            Conversation::Fresh if self.holds => Err(ProtoError::new(
                crate::proto::E_SESSION_EXISTS,
                "the child has already been given a prompt or a conversation; it is not given its task again",
            )),
            Conversation::Fresh => {
                let argv_named = session_migration::session_file_of(&self.argv);
                start::no_history(
                    &self.cwd,
                    archive,
                    self.had_turn,
                    [
                        self.session_file.as_deref(),
                        self.named_file.as_deref().filter(|f| !f.is_empty()),
                        argv_named.as_deref(),
                    ],
                )
            }
        }
    }

    /// Its process is gone or going, and with it whoever was typing into it.
    /// A live claim is on the file, not the process, and stays.
    fn hand_back_to_parent(&mut self) {
        self.user_input.clear();
        if self.claimers.is_empty() {
            self.driver = "parent".into();
            self.user_spoke = false;
        }
    }

    /// [`Agent::hand_back_to_parent`], and what tells the parent when a user
    /// who had spoken is no longer attached.
    fn end_attachment(&mut self) -> Option<Notice> {
        let attached = self.driver == "user" && self.user_spoke;
        self.hand_back_to_parent();
        (attached && self.driver == "parent").then(|| Notice {
            parent_session: self.parent_session.clone(),
            child_id: self.child_id.clone(),
            event: EventKind::AgentDetach {
                child_id: self.child_id.clone(),
                name: self.name.clone(),
                last_text: self.last_text.clone(),
            },
        })
    }

    fn parent_session_claimed_externally(&self) -> bool {
        !self.claimers.is_empty() || (self.residency == "parked" && self.driver == "external")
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
            had_turn: self.had_turn,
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
            "had_turn": self.had_turn,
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
            had_turn: self.had_turn,
        }
    }

    fn persist(&self, home: &Path) {
        let dir = home.join("agents");
        let _ = std::fs::create_dir_all(&dir);
        let disk = DiskAgent {
            child_id: self.child_id.clone(),
            parent_session: self.parent_session.clone(),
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
            last_text: self.last_text.clone(),
            last_settle: self.last_settle.clone(),
            idle_since: self.idle_since,
            claimed: self.claimed,
            had_turn: Some(self.had_turn),
            claimed_from: self.claimed_from.clone(),
        };
        if let Ok(bytes) = serde_json::to_vec_pretty(&disk) {
            let path = dir.join(format!("{}.json", self.child_id));
            let tmp = dir.join(format!(
                ".{}.json.tmp.{}",
                self.child_id,
                std::process::id()
            ));
            // The record holds provider credentials. Create atomically with 0600 so
            // it is never readable by other users or half-written on crash.
            let write_ok = {
                #[cfg(unix)]
                {
                    use std::io::Write;
                    use std::os::unix::fs::OpenOptionsExt;
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create(true)
                        .truncate(true)
                        .mode(0o600)
                        .open(&tmp)
                        .and_then(|mut f| f.write_all(&bytes))
                }
                #[cfg(not(unix))]
                {
                    std::fs::write(&tmp, &bytes)
                }
            };
            if write_ok.is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            } else {
                let _ = std::fs::remove_file(&tmp);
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

struct Spawned {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    stdout: tokio::process::ChildStdout,
    stderr: tokio::process::ChildStderr,
    pid: u32,
    /// Kept open for the child's lifetime so writes on the runner's status pipe
    /// do not EPIPE, then closed automatically when the child exits.
    #[cfg(unix)]
    status_read: std::os::fd::OwnedFd,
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
    let (status_read, status_write) = {
        let life = task::lifeline()?;
        let (status_read, status_write) = crate::sys::pipe_cloexec()?;
        let status_write = crate::sys::dup_cloexec_high(&status_write)?;
        crate::sys::apply_runner_setup_tokio(
            &mut cmd,
            life.read.as_raw_fd(),
            status_write.as_raw_fd(),
        );
        (status_read, status_write)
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
        #[cfg(unix)]
        status_read,
    })
}

/// Whether the `agent_input` op `op` adds to the child's conversation. An op
/// that is not known to add nothing is taken to add something: `rpc_line`
/// passes it on to pi as it is.
fn puts_content(op: &str) -> bool {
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
    let Some(v) = crate::lifecycle::cached_config_json(home) else {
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

    #[test]
    fn push_stderr_handles_multibyte_utf8_without_panic() {
        let dir =
            std::env::temp_dir().join(format!("pi-famulus-hosted-utf8-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let hosted = Hosted::new(dir.clone(), tx);
        {
            let mut g = hosted.inner.lock().unwrap();
            let mut agent = Agent::new("ch_utf8", "s1", "r1", "n", "tok", vec![], "/tmp".into());
            agent.generation = 1;
            g.agents.insert("ch_utf8".into(), agent);
        }
        // Push >4000 bytes of 3-byte UTF-8 characters so len - 4000 lands mid-char.
        let chunk = "中".repeat(1500);
        hosted.push_stderr("ch_utf8", 1, &chunk);
        let len = hosted.inner.lock().unwrap().agents["ch_utf8"].stderr.len();
        assert!(len <= 4000 && len > 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_skips_rewriting_already_parked_agent_files() {
        let dir =
            std::env::temp_dir().join(format!("pi-famulus-hosted-load-{}", std::process::id()));
        let agents_dir = dir.join("agents");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&agents_dir).unwrap();
        let path = agents_dir.join("ch_parked.json");
        let raw = r#"{"child_id":"ch_parked","parent_session":"s1","run_id":"r1","name":"a","token":"t","argv":[],"cwd":"/tmp","env":{},"residency":"parked","activity":"idle","driver":"parent","session_file":null,"pi_session_id":null,"cache_expires_at":null,"last_text":"hi"}"#;
        std::fs::write(&path, raw).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let hosted = Hosted::new(dir.clone(), tx);
        assert!(hosted
            .inner
            .lock()
            .unwrap()
            .agents
            .contains_key("ch_parked"));
        // File content stays verbatim (not pretty-printed/rewritten) when state is unchanged.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn eviction_leaves_a_fresh_prompt_behind() {
        let dir =
            std::env::temp_dir().join(format!("pi-famulus-hosted-prompt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let prompts = dir.join("agents/prompts");
        std::fs::create_dir_all(&prompts).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let hosted = Hosted::new(dir.clone(), tx);
        for id in ["ch_fresh", "ch_stale"] {
            let mut a = Agent::new(id, "parent", "r1", id, "t", vec![], "/tmp".into());
            a.residency = "parked".into();
            a.activity = "idle".into();
            a.idle_since = Some(100);
            a.persist(&dir);
            hosted.inner.lock().unwrap().agents.insert(id.into(), a);
            std::fs::write(prompts.join(format!("{id}.md")), "sys").unwrap();
        }
        std::fs::File::options()
            .write(true)
            .open(prompts.join("ch_stale.md"))
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(3_600))
            .unwrap();

        let mut evicted = hosted.evict_parked_for_gc(10, 10, 10, 1_000);
        evicted.sort();

        assert_eq!(evicted, ["ch_fresh", "ch_stale"]);
        assert!(!dir.join("agents/ch_fresh.json").exists());
        assert!(prompts.join("ch_fresh.md").exists());
        assert!(!prompts.join("ch_stale.md").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn evict_parked_for_gc_enforces_per_session_fifo_even_when_parent_live() {
        let dir =
            std::env::temp_dir().join(format!("pi-famulus-hosted-fifo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let hosted = Hosted::new(dir.clone(), tx);
        {
            let mut g = hosted.inner.lock().unwrap();
            for (id, residency, driver, idle) in [
                ("ch_warm", "warm", "parent", 100),
                ("ch_user", "parked", "user", 100),
                ("ch_p1", "parked", "parent", 100),
                ("ch_p2", "parked", "parent", 200),
                ("ch_p3", "parked", "parent", 300),
            ] {
                let mut a = Agent::new(id, "live-parent", "r1", id, "t", vec![], "/tmp".into());
                a.residency = residency.into();
                a.activity = "idle".into();
                a.driver = driver.into();
                a.idle_since = Some(idle);
                g.agents.insert(id.into(), a);
            }
        }
        // Per-session cap = 1 evicts oldest parked (ch_p1, ch_p2), keeps ch_p3, ch_warm, ch_user.
        let ids = hosted.evict_parked_for_gc(86_400_000, 10, 1, 1_000);
        assert_eq!(ids, vec!["ch_p1", "ch_p2"]);
        let remaining = hosted.all_ids();
        assert!(remaining.contains("ch_warm"));
        assert!(remaining.contains("ch_user"));
        assert!(remaining.contains("ch_p3"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A park and respawn, or nothing having been sent yet, is seen under the
    /// hold that enqueues the input.
    #[tokio::test]
    async fn input_goes_only_to_the_process_it_was_checked_against() {
        let home =
            std::env::temp_dir().join(format!("pi-famulus-hosted-swap-{}", std::process::id()));
        let (tx, _rx) = mpsc::unbounded_channel();
        let hosted = Hosted::new(home.clone(), tx);
        let (stdin, mut sent) = mpsc::unbounded_channel();
        hosted.insert_warm_for_test("ch_a", "s1");
        hosted
            .inner
            .lock()
            .unwrap()
            .agents
            .get_mut("ch_a")
            .unwrap()
            .stdin = Some(stdin);
        for (conversation, holds) in [(Conversation::Required, true), (Conversation::Fresh, false)]
        {
            hosted
                .inner
                .lock()
                .unwrap()
                .agents
                .get_mut("ch_a")
                .unwrap()
                .holds = holds;
            let checked = hosted.ensure_warm("ch_a", conversation).await.unwrap();
            hosted
                .inner
                .lock()
                .unwrap()
                .agents
                .get_mut("ch_a")
                .unwrap()
                .generation += 1;

            let refused = hosted
                .rpc_ready(
                    "ch_a",
                    "prompt",
                    "hi",
                    "parent",
                    None,
                    Some((checked, conversation)),
                )
                .await
                .unwrap_err();

            assert!(refused.message.contains("restarted"), "{refused:?}");
            assert!(sent.try_recv().is_err(), "{conversation:?} was sent");
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The scan's answer is looked at again at the removal.
    #[cfg(unix)]
    #[test]
    fn what_stopped_being_a_file_of_the_archive_is_left() {
        let home =
            std::env::temp_dir().join(format!("pi-famulus-hosted-commit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let archive = session_migration::archive_dir(&home);
        std::fs::create_dir_all(&archive).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let hosted = Hosted::new(home.clone(), tx);
        let [dir, link, outside, plain] =
            ["dir.jsonl", "link.jsonl", "../outside.jsonl", "plain.jsonl"].map(|n| archive.join(n));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("held"), "x").unwrap();
        std::fs::write(&outside, "{}").unwrap();
        std::fs::write(&plain, "{}").unwrap();
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let candidates = [dir.clone(), link.clone(), outside.clone(), plain.clone()];
        // Past the retention and the slack for a file just written.
        std::thread::sleep(Duration::from_millis(2_100));

        let removed = hosted.commit_archive_removals(&candidates, 0, usize::MAX);

        assert_eq!(removed, Ok(1));
        assert!(!plain.exists());
        for kept in [dir.join("held"), link, outside] {
            assert!(std::fs::symlink_metadata(&kept).is_ok(), "{kept:?}");
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A file named for no child, and nothing but the start to say it is in
    /// use until the child names it.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_file_a_start_chose_is_in_use_until_the_start_is_over() {
        let home =
            std::env::temp_dir().join(format!("pi-famulus-hosted-pin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let archive = session_migration::archive_dir(&home);
        std::fs::create_dir_all(&archive).unwrap();
        let file = archive.join("explicit.jsonl");
        std::fs::write(&file, "{}").unwrap();
        tokio::time::sleep(Duration::from_millis(2_100)).await;
        let (tx, _rx) = mpsc::unbounded_channel();
        let hosted = Hosted::new(home.clone(), tx);
        // Reads what it is sent and answers nothing.
        let argv = ["/bin/sh", "-c", "exec cat >/dev/null"].map(String::from);
        let starting = tokio::spawn({
            let hosted = hosted.clone();
            let named = file.to_string_lossy().into_owned();
            async move {
                hosted
                    .spawn(
                        "s1",
                        "ch_0000000a",
                        "r",
                        "n",
                        argv.to_vec(),
                        Some(named),
                        "/".into(),
                        HashMap::new(),
                        Conversation::Unsaid,
                    )
                    .await
            }
        });
        while !hosted.all_ids().contains("ch_0000000a") {
            tokio::task::yield_now().await;
        }

        let while_starting =
            hosted.commit_archive_removals(std::slice::from_ref(&file), 0, usize::MAX);
        let kept = file.exists();
        hosted.park("ch_0000000a", "test").unwrap();
        assert!(starting.await.unwrap().is_err());

        assert_eq!(while_starting, Ok(0));
        assert!(kept, "the file being opened was removed");
        // The start is over and nothing else names it.
        let after = hosted.commit_archive_removals(std::slice::from_ref(&file), 0, usize::MAX);
        assert_eq!(after, Ok(1));
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A child that neither reads nor answers: it says its pid and sleeps,
    /// whatever happens to its stdin.
    #[cfg(unix)]
    fn start_hung(
        hosted: &Hosted,
        pid_file: PathBuf,
    ) -> tokio::task::JoinHandle<Result<Value, ProtoError>> {
        let script = format!("echo $$ > '{}'; exec sleep 120", pid_file.display());
        let argv = ["/bin/sh", "-c", script.as_str()].map(String::from);
        let hosted = hosted.clone();
        tokio::spawn(async move {
            hosted
                .spawn(
                    "s1",
                    "ch_0000000a",
                    "r",
                    "n",
                    argv.to_vec(),
                    None,
                    "/".into(),
                    HashMap::new(),
                    Conversation::Unsaid,
                )
                .await
        })
    }

    #[cfg(unix)]
    async fn pid_in(file: &Path) -> u32 {
        for _ in 0..500 {
            let text = std::fs::read_to_string(file).unwrap_or_default();
            if let Ok(pid) = text.trim().parse() {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the child never started");
    }

    #[cfg(unix)]
    async fn gone(pid: u32) -> bool {
        for _ in 0..500 {
            if !task::pid_alive(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    /// Parked while it was starting, a child that never answers and does not
    /// exit with its stdin is stopped once its start is given up: replaced,
    /// or out of time. The replacement is another process.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_hung_start_is_stopped_and_its_replacement_is_not() {
        let (dir, hosted) = trim_home("hung");
        let [first_pid, second_pid] = ["first", "second"].map(|n| dir.join(n));
        let first = start_hung(&hosted, first_pid.clone());
        let old = pid_in(&first_pid).await;
        hosted.park("ch_0000000a", "test").unwrap();
        let second = start_hung(&hosted, second_pid.clone());
        let new = pid_in(&second_pid).await;

        assert!(first.await.unwrap().is_err());
        let old_gone = gone(old).await;
        let new_alive = task::pid_alive(new);
        // Parked in turn, and this time nothing replaces it.
        hosted.park("ch_0000000a", "test").unwrap();
        assert!(second.await.unwrap().is_err());
        let new_gone = gone(new).await;
        let counted = hosted.warm_count();
        // Only what a failure leaves behind, by the pid it gave.
        for (pid, gone) in [(old, old_gone), (new, new_gone)] {
            if !gone {
                let _ = crate::sys::kill_pid(pid, crate::sys::SIGKILL);
            }
        }

        assert!(old_gone, "the replaced process was left running");
        assert!(
            new_alive,
            "the replacement was signalled for another's start"
        );
        assert!(
            new_gone,
            "the process of a start out of time was left running"
        );
        assert_eq!(counted, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_claimed_parked_agent_is_protected_from_every_gc_path() {
        let dir =
            std::env::temp_dir().join(format!("pi-famulus-hosted-claimed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("agents")).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let hosted = Hosted::new(dir.clone(), tx);
        let claimed_file = "/sessions/claimed.jsonl";
        // A parked child of `parent`.
        let park = |id: &str, parent: &str, idle: u64, file: Option<&str>| {
            let mut g = hosted.inner.lock().unwrap();
            let mut a = Agent::new(id, parent, "r1", id, "t", vec![], "/tmp".into());
            a.residency = "parked".into();
            a.activity = "idle".into();
            a.idle_since = Some(idle);
            a.session_file = file.map(str::to_string);
            if let Some(file) = file {
                g.by_file.insert(file.to_string(), id.to_string());
            }
            g.agents.insert(id.into(), a);
        };
        park("ch_claimed", "parent", 100, Some(claimed_file));
        // An interactive pi opens the parked child's session file.
        assert_eq!(
            hosted
                .claim_owner(1, "owner", Some(claimed_file))
                .as_deref(),
            Some("ch_claimed")
        );

        // TTL expiry.
        park("ch_expired", "owner", 100, None);
        let evicted = hosted.evict_parked_for_gc(10, 100, 100, 1_000);
        assert_eq!(evicted, vec!["ch_expired"]);
        assert!(hosted.all_ids().contains("ch_claimed"));

        // Per-session and global cap overflow.
        for (per_session, global) in [(0, 100), (100, 0)] {
            park("ch_over", "owner", 500, None);
            let evicted = hosted.evict_parked_for_gc(86_400_000, global, per_session, 1_000);
            assert_eq!(evicted, vec!["ch_over"]);
            assert!(hosted.all_ids().contains("ch_claimed"));
        }

        // Immediate trim when one more child parks past the per-session cap.
        // The claimed child is the oldest.
        let cap = crate::gc::MAX_PARKED_AGENTS_PER_SESSION;
        for i in 0..=cap {
            park(&format!("ch_fill{i}"), "owner", 600 + i as u64, None);
        }
        hosted.trim_after_park(&format!("ch_fill{cap}"));
        let remaining = hosted.all_ids();
        assert!(!remaining.contains("ch_fill0"));
        assert!(remaining.contains("ch_claimed"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_claim_drives_the_child_only_while_its_pi_is_connected() {
        let (dir, hosted) = trim_home("claim-conn");
        park_at(&hosted, "ch_a", "parent", 100);
        {
            let mut g = hosted.inner.lock().unwrap();
            g.agents.get_mut("ch_a").unwrap().session_file = Some("/s/a.jsonl".into());
            g.by_file.insert("/s/a.jsonl".into(), "ch_a".into());
        }
        hosted.claim_owner(7, "owner", Some("/s/a.jsonl")).unwrap();
        hosted.claim_owner(8, "owner", Some("/s/a.jsonl")).unwrap();
        let day = 86_400_000;
        let later = now_ms() + 2 * day;
        hosted.drop_conn(7);
        assert!(hosted.evict_parked_for_gc(day, 10, 10, later).is_empty());
        let driver = |hosted: &Hosted| hosted.inner.lock().unwrap().agents["ch_a"].driver.clone();
        assert_eq!(driver(&hosted), "external", "one claimer is still there");

        let before = now_ms();
        hosted.drop_conn(8);
        assert_eq!(driver(&hosted), "parent");
        let record: Value =
            serde_json::from_slice(&std::fs::read(dir.join("agents/ch_a.json")).unwrap()).unwrap();
        assert_eq!(record["driver"], "parent");
        assert!(record["idle_since"].as_u64().unwrap() >= before);
        assert!(hosted.evict_parked_for_gc(day, 10, 10, before).is_empty());
        assert_eq!(hosted.evict_parked_for_gc(day, 10, 10, later), ["ch_a"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Input from a user that reaches a claimed child too late to be sent,
    /// as when it was parked and claimed on the way, attaches nobody.
    #[tokio::test]
    async fn user_input_that_cannot_be_sent_leaves_a_claimed_child_external() {
        let (dir, hosted) = trim_home("claim-input");
        park_at(&hosted, "ch_a", "parent", 100);
        {
            let mut g = hosted.inner.lock().unwrap();
            g.agents.get_mut("ch_a").unwrap().session_file = Some("/s/a.jsonl".into());
            g.by_file.insert("/s/a.jsonl".into(), "ch_a".into());
        }
        hosted.claim_owner(7, "owner", Some("/s/a.jsonl")).unwrap();

        let sent = hosted
            .rpc_ready("ch_a", "prompt", "hi", "user", None, None)
            .await;

        assert!(sent.is_err(), "there is no process to take it");
        assert_eq!(
            hosted.lookup(Some("ch_a"), None).unwrap().driver,
            "external"
        );
        let record: Value =
            serde_json::from_slice(&std::fs::read(dir.join("agents/ch_a.json")).unwrap()).unwrap();
        assert_eq!(record["driver"], "external");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn detaches(notices: &mut mpsc::UnboundedReceiver<Notice>) -> usize {
        std::iter::from_fn(|| notices.try_recv().ok())
            .filter(|n| matches!(n.event, EventKind::AgentDetach { .. }))
            .count()
    }

    fn driven(hosted: &Hosted, id: &str) -> (String, bool, Option<u64>) {
        let g = hosted.inner.lock().unwrap();
        let a = &g.agents[id];
        (a.driver.clone(), a.user_spoke, a.idle_since)
    }

    /// A cache that keeps the child warm past the attachment's end.
    fn keep_warm(hosted: &Hosted, id: &str) {
        let mut g = hosted.inner.lock().unwrap();
        g.agents.get_mut(id).unwrap().cache_expires_at = Some(now_ms() + 2 * LATER);
    }

    /// Past the ten minutes a user's attachment lasts.
    const LATER: u64 = 11 * 60 * 1000;

    #[tokio::test]
    async fn an_op_that_adds_nothing_leaves_the_driver_and_the_idle_clock() {
        let (dir, hosted) = trim_home("look");
        let mut sent = hosted.insert_idle_for_test("ch_a", "s1");
        let before = driven(&hosted, "ch_a");

        for op in [
            "get_entries",
            "get_state",
            "get_session_stats",
            "get_last_assistant_text",
            "abort",
            "clear_queue",
            "set_steering_mode",
        ] {
            for success in [true, false] {
                let _ = hosted
                    .answered_for_test(&mut sent, "ch_a", op, "user", success)
                    .await;
                assert_eq!(driven(&hosted, "ch_a"), before, "{op} {success}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_refused_user_prompt_attaches_nobody() {
        let dir = std::env::temp_dir().join(format!(
            "pi-famulus-hosted-refused-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, mut notices) = mpsc::unbounded_channel();
        let hosted = Hosted::new(dir.clone(), tx);
        let mut sent = hosted.insert_idle_for_test("ch_a", "s1");
        keep_warm(&hosted, "ch_a");

        let refused = hosted
            .answered_for_test(&mut sent, "ch_a", "prompt", "user", false)
            .await;

        assert!(refused.is_err());
        let (driver, spoke, idle) = driven(&hosted, "ch_a");
        assert_eq!((driver.as_str(), spoke), ("parent", false));
        assert!(idle.is_some(), "no idle clock");
        hosted.tick(now_ms() + LATER);
        assert_eq!(detaches(&mut notices), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_users_turn_attaches_and_later_detaches_once() {
        let dir = std::env::temp_dir().join(format!(
            "pi-famulus-hosted-turn-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, mut notices) = mpsc::unbounded_channel();
        let hosted = Hosted::new(dir.clone(), tx);
        let mut sent = hosted.insert_idle_for_test("ch_a", "s1");
        keep_warm(&hosted, "ch_a");

        let reply = hosted
            .answered_for_test(&mut sent, "ch_a", "prompt", "user", true)
            .await
            .unwrap();
        assert_eq!(reply["driver"], "user");
        hosted.event_for_test("ch_a", "agent_start");
        hosted.event_for_test("ch_a", "agent_settled");
        assert_eq!(driven(&hosted, "ch_a").0, "user");

        hosted.tick(now_ms() + LATER);
        hosted.tick(now_ms() + LATER);

        assert_eq!(driven(&hosted, "ch_a").0, "parent");
        assert_eq!(detaches(&mut notices), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// However the process goes, the parent hears that the user stopped
    /// talking to the child, once.
    #[tokio::test]
    async fn an_attachment_that_ends_with_the_process_is_reported() {
        for end in ["park", "cold-cache", "exit"] {
            let dir = std::env::temp_dir().join(format!(
                "pi-famulus-hosted-{end}-{}-{}",
                std::process::id(),
                now_ms()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let (tx, mut notices) = mpsc::unbounded_channel();
            let hosted = Hosted::new(dir.clone(), tx);
            let mut sent = hosted.insert_idle_for_test("ch_a", "s1");
            hosted
                .answered_for_test(&mut sent, "ch_a", "prompt", "user", true)
                .await
                .unwrap();
            hosted.event_for_test("ch_a", "agent_start");
            hosted.event_for_test("ch_a", "agent_settled");
            assert_eq!(detaches(&mut notices), 0);

            match end {
                "park" => hosted.park("ch_a", "test").unwrap(),
                // Without a prompt cache: well before the attachment's ten
                // minutes.
                "cold-cache" => {
                    hosted.tick(now_ms() + 3 * 60 * 1000);
                }
                _ => hosted.on_exit("ch_a", 0, Some(0)),
            }

            assert_eq!(driven(&hosted, "ch_a").0, "parent", "{end}");
            assert_eq!(detaches(&mut notices), 1, "{end}");
            hosted.tick(now_ms() + LATER);
            hosted.on_exit("ch_a", 0, Some(0));
            assert_eq!(detaches(&mut notices), 0, "{end}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn an_ended_attachment_leaves_an_idle_child_an_idle_clock() {
        let (dir, hosted) = trim_home("release");
        let _sent = hosted.insert_idle_for_test("ch_a", "s1");
        {
            let mut g = hosted.inner.lock().unwrap();
            let a = g.agents.get_mut("ch_a").unwrap();
            a.driver = "user".into();
            a.idle_since = None;
        }

        hosted.release_driver("ch_a");

        assert!(driven(&hosted, "ch_a").2.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A park closes a child's stdin; the process may still be at work.
    #[test]
    fn a_parked_child_counts_until_its_process_is_done() {
        let (dir, hosted) = trim_home("winding");
        let counted = || (hosted.warm_count(), hosted.warm_children().len());
        for (activity, done) in [("running", "agent_settled"), ("starting", "exit")] {
            let _sent = hosted.insert_idle_for_test("ch_a", "s1");
            hosted
                .inner
                .lock()
                .unwrap()
                .agents
                .get_mut("ch_a")
                .unwrap()
                .activity = activity.into();
            hosted.park("ch_a", "test").unwrap();
            assert_eq!(counted(), (1, 1), "{activity}");
            match done {
                "exit" => hosted.on_exit("ch_a", 0, Some(0)),
                event => hosted.event_for_test("ch_a", event),
            }
            assert_eq!(counted(), (0, 0), "{activity}");
        }
        // A turn that starts after the park.
        let _sent = hosted.insert_idle_for_test("ch_a", "s1");
        hosted.park("ch_a", "test").unwrap();
        assert_eq!(counted(), (0, 0));
        hosted.event_for_test("ch_a", "agent_start");
        assert_eq!(counted(), (1, 1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The claim ends with the daemon that saw it, too.
    #[test]
    fn a_restart_gives_a_claimed_child_back_to_its_parent() {
        let (dir, hosted) = trim_home("claim-restart");
        park_at(&hosted, "ch_a", "parent", now_ms());
        {
            let mut g = hosted.inner.lock().unwrap();
            g.agents.get_mut("ch_a").unwrap().session_file = Some("/s/a.jsonl".into());
            g.by_file.insert("/s/a.jsonl".into(), "ch_a".into());
        }
        hosted.claim_owner(7, "first", Some("/s/a.jsonl")).unwrap();
        hosted.claim_owner(8, "second", Some("/s/a.jsonl")).unwrap();
        assert_eq!(
            hosted.inner.lock().unwrap().agents["ch_a"].parent_session,
            "second"
        );
        drop(hosted);

        let (tx, _rx) = mpsc::unbounded_channel();
        let hosted = Hosted::new(dir.clone(), tx);

        assert_eq!(
            hosted.inner.lock().unwrap().agents["ch_a"].parent_session,
            "parent"
        );
        let record: Value =
            serde_json::from_slice(&std::fs::read(dir.join("agents/ch_a.json")).unwrap()).unwrap();
        assert_eq!(record["parent_session"], "parent");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_user_driven_child_that_exits_or_fails_is_the_parents_again() {
        let (dir, hosted) = trim_home("driver-exit");
        {
            let mut g = hosted.inner.lock().unwrap();
            for id in ["ch_exit", "ch_fail"] {
                let mut a = Agent::new(id, "parent", "r1", id, "t", vec![], "/tmp".into());
                a.residency = "warm".into();
                a.activity = "idle".into();
                a.driver = "user".into();
                a.generation = 1;
                g.agents.insert(id.into(), a);
            }
        }
        hosted.on_exit("ch_exit", 1, Some(0));
        hosted.mark_failed("ch_fail", 1, "boom");
        let day = 86_400_000;
        let evicted = hosted.evict_parked_for_gc(day, 10, 10, now_ms() + 2 * day);
        assert_eq!(evicted, ["ch_exit", "ch_fail"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_just_failed_agent_is_not_swept_as_infinitely_old() {
        let dir =
            std::env::temp_dir().join(format!("pi-famulus-hosted-failed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let hosted = Hosted::new(dir.clone(), tx);
        {
            // `spawn` clears `idle_since` before it starts the process.
            let mut g = hosted.inner.lock().unwrap();
            for id in ["ch_failed", "ch_unstamped"] {
                let mut a = Agent::new(id, "parent", "r1", id, "t", vec![], "/tmp".into());
                a.residency = "warm".into();
                g.agents.insert(id.into(), a);
            }
            g.agents.get_mut("ch_unstamped").unwrap().activity = "idle".into();
        }
        hosted.mark_failed("ch_failed", 0, "spawn failed");
        let failed_at = now_ms();
        let hour = 3_600_000;
        assert!(hosted
            .evict_parked_for_gc(hour, 100, 100, failed_at)
            .is_empty());
        // Retention counts from the failure. An agent with no timestamp at
        // all is never old.
        let evicted = hosted.evict_parked_for_gc(hour, 100, 100, failed_at + hour);
        assert_eq!(evicted, ["ch_failed"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn trim_home(tag: &str) -> (PathBuf, Hosted) {
        let dir = std::env::temp_dir().join(format!(
            "pi-famulus-hosted-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let hosted = Hosted::new(dir.clone(), tx);
        (dir, hosted)
    }

    /// Add a child parked at `idle` and run the trim its park triggers.
    fn park_at(hosted: &Hosted, id: &str, parent: &str, idle: u64) {
        {
            let mut g = hosted.inner.lock().unwrap();
            let mut a = Agent::new(id, parent, "r1", id, "t", vec![], "/tmp".into());
            a.residency = "parked".into();
            a.activity = "idle".into();
            a.idle_since = Some(idle);
            let home = g.home.clone();
            a.persist(&home);
            g.agents.insert(id.into(), a);
        }
        hosted.trim_after_park(id);
    }

    fn sorted_ids(hosted: &Hosted) -> Vec<String> {
        let mut ids: Vec<String> = hosted.all_ids().into_iter().collect();
        ids.sort();
        ids
    }

    #[test]
    fn a_child_parked_again_is_the_newest_of_its_parent() {
        let (dir, hosted) = trim_home("again");
        let cap = crate::gc::MAX_PARKED_AGENTS_PER_SESSION;
        park_at(&hosted, "ch_a", "p", 1);
        for i in 1..cap {
            park_at(&hosted, &format!("ch_b{i:03}"), "p", 10 + i as u64);
        }
        // Resumed, then parked again.
        {
            let mut g = hosted.inner.lock().unwrap();
            let a = g.agents.get_mut("ch_a").unwrap();
            a.residency = "warm".into();
            a.activity = "running".into();
        }
        hosted.park("ch_a", "retention").unwrap();
        park_at(&hosted, "ch_new", "p", now_ms());
        assert!(hosted.all_ids().contains("ch_a"));
        assert!(!hosted.all_ids().contains("ch_b001"));
        assert_eq!(hosted.all_ids().len(), cap);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_parent_over_its_cap_evicts_only_its_own_oldest() {
        let (dir, hosted) = trim_home("parents");
        let cap = crate::gc::MAX_PARKED_AGENTS_PER_SESSION;
        for p in 0..4 {
            for i in 0..cap {
                let idle = (p * cap + i) as u64 + 1;
                park_at(&hosted, &format!("ch_{p}_{i:03}"), &format!("p{p}"), idle);
            }
        }
        let mut expected = sorted_ids(&hosted);
        assert_eq!(expected.len(), crate::gc::MAX_PARKED_AGENTS);
        assert!(!dir.join("manager.log").exists());

        park_at(&hosted, "ch_1_new", "p1", 10_000);

        expected.retain(|id| id != "ch_1_000");
        expected.push("ch_1_new".into());
        expected.sort();
        assert_eq!(sorted_ids(&hosted), expected);
        assert!(!dir.join("agents/ch_1_000.json").exists());
        assert!(dir.join("agents/ch_0_000.json").exists());
        // Running the trim again changes nothing, and logs nothing.
        hosted.trim_after_park("ch_1_new");
        assert_eq!(sorted_ids(&hosted), expected);
        let log = std::fs::read_to_string(dir.join("manager.log")).unwrap_or_default();
        let lines: Vec<&str> = log.lines().filter(|l| l.contains("parked agent")).collect();
        assert_eq!(lines.len(), 1, "{log}");
        assert!(
            lines[0].contains("1 parked agent(s) over cap: ch_1_000"),
            "{log}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_park_and_the_following_exit_count_the_child_once() {
        let (dir, hosted) = trim_home("exit");
        let cap = crate::gc::MAX_PARKED_AGENTS_PER_SESSION;
        for i in 0..cap {
            park_at(&hosted, &format!("ch_b{i:03}"), "p", 10 + i as u64);
        }
        {
            let mut g = hosted.inner.lock().unwrap();
            let mut a = Agent::new("ch_a", "p", "r1", "a", "t", vec![], "/tmp".into());
            a.residency = "warm".into();
            a.activity = "idle".into();
            a.generation = 1;
            g.agents.insert("ch_a".into(), a);
        }
        hosted.park("ch_a", "retention").unwrap();
        let after_park = sorted_ids(&hosted);
        assert_eq!(after_park.len(), cap);
        assert!(!after_park.contains(&"ch_b000".to_string()));
        hosted.on_exit("ch_a", 1, Some(0));
        assert_eq!(sorted_ids(&hosted), after_park);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_restart_keeps_the_newest_records_by_idle_since_within_the_cap() {
        let dir = std::env::temp_dir().join(format!(
            "pi-famulus-hosted-restart-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(dir.join("agents")).unwrap();
        let total = crate::gc::MAX_PARKED_AGENTS + 44;
        let now = now_ms();
        for i in 0..total {
            let id = format!("ch_{i:04}");
            let path = dir.join(format!("agents/{id}.json"));
            let record = json!({
                "child_id": id, "parent_session": format!("p{}", i % 8), "run_id": "r1",
                "name": "a", "token": "t", "argv": [], "cwd": "/tmp", "env": {},
                "residency": "parked", "activity": "idle", "driver": "parent",
                "session_file": null, "pi_session_id": null, "cache_expires_at": null,
                "last_text": "", "idle_since": now - 3_600_000 + i as u64,
            });
            std::fs::write(&path, record.to_string()).unwrap();
            // The newest by `idle_since` has the oldest mtime.
            let age = Duration::from_secs(60 + i as u64);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - age)
                .unwrap();
        }
        let (tx, _rx) = mpsc::unbounded_channel();
        let hosted = Hosted::new(dir.clone(), tx);
        let chosen = crate::gc::scan_agent_records_at(
            &dir,
            &hosted.all_ids(),
            86_400_000,
            crate::gc::MAX_PARKED_AGENTS_PER_SESSION,
            crate::gc::MAX_PARKED_AGENTS,
            now_ms(),
            true,
        );
        hosted.commit_record_removals(&chosen);
        let mut left: Vec<String> = std::fs::read_dir(dir.join("agents"))
            .unwrap()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().unwrap();
                name.strip_suffix(".json").map(str::to_string)
            })
            .collect();
        left.sort();
        let newest: Vec<String> = (44..total).map(|i| format!("ch_{i:04}")).collect();
        assert_eq!(left.len(), newest.len());
        assert_eq!(left, newest);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
