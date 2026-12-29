//! What the daemon reclaims, and the one question asked before it removes or
//! moves anything.

use super::*;
use crate::hosted::session_migration::{self, MIGRATION_BATCH};

/// Passage through the gate for one step of removing or moving. An upgrade
/// does not go on to close the connections while one is held.
pub(crate) type Pass = tokio::sync::OwnedRwLockReadGuard<()>;

/// The one question asked before anything is removed or moved. `None` while an
/// in-place upgrade has paused requests, in the grace after one, and once a
/// shutdown is decided. Never waits.
pub(super) fn removals_allowed(st: &DaemonState) -> Option<Pass> {
    if st.shutdown || st.upgrading || st.hold_idle {
        return None;
    }
    st.gate.clone().try_read_owned().ok()
}

/// [`removals_allowed`], for one that does not hold the state lock.
fn pass(state: &Shared) -> Option<Pass> {
    removals_allowed(&state.lock().unwrap())
}

/// How long each kind of data is kept; read once per daemon.
#[derive(Clone, Copy)]
struct Retentions {
    gone: u64,
    empty: u64,
    task: u64,
    parked: u64,
    archive: u64,
}

impl Retentions {
    fn read(home: &Path) -> Retentions {
        let read = |r: Result<u64, String>, default: u64| {
            r.unwrap_or_else(|e| {
                lifecycle::log_line(home, &format!("config: {e}; using the default"));
                default
            })
        };
        Retentions {
            gone: read(
                crate::gc::retention_ms(home),
                crate::gc::DEFAULT_RETENTION_MS,
            ),
            empty: read(
                crate::gc::empty_retention_ms(home),
                crate::gc::DEFAULT_EMPTY_RETENTION_MS,
            ),
            task: read(
                crate::gc::task_retention_ms(home),
                crate::gc::DEFAULT_TASK_RETENTION_MS,
            ),
            parked: read(
                crate::gc::parked_agent_retention_ms(home),
                crate::gc::DEFAULT_PARKED_AGENT_RETENTION_MS,
            ),
            archive: read(
                crate::gc::subagent_session_retention_ms(home),
                crate::gc::DEFAULT_SUBAGENT_SESSION_RETENTION_MS,
            ),
        }
    }

    fn shortest(&self) -> u64 {
        let records = self.gone.min(self.empty).min(self.task).min(self.parked);
        records.min(self.archive)
    }
}

/// Most session directories the sweep before an idle exit takes.
const IDLE_SWEEP_MAX_SESSIONS: usize = 256;
/// Most child session files it moves.
const IDLE_SWEEP_MAX_MOVES: usize = 64;
/// Most expired files of the archive it looks at.
const IDLE_SWEEP_MAX_ARCHIVED: usize = 256;

/// What the sweep before an idle exit needs from the schedule.
pub(super) struct Sweeper {
    keep: Retentions,
    /// Before this, on the daemon clock, no session directory is removed: the
    /// pis of a daemon just started have not reconnected. It is when the
    /// first tick is due.
    from_ms: u64,
    /// A session sweep has completed in this daemon's lifetime.
    swept: std::sync::atomic::AtomicBool,
    /// Held by the idle-exit sweep under way.
    idle: tokio::sync::Mutex<()>,
}

impl Sweeper {
    fn new(keep: Retentions, from_ms: u64) -> Sweeper {
        Sweeper {
            keep,
            from_ms,
            swept: Default::default(),
            idle: Default::default(),
        }
    }
}

/// A daemon that only ever serves short pi invocations idles out before its
/// first tick, so unless a session sweep has completed it runs a bounded one
/// on the way out, waiting for the first tick's moment if there is something
/// to remove.
pub(super) async fn sweep_before_idle_exit(state: Shared) {
    let (sweeper, home, clock) = {
        let st = state.lock().unwrap();
        let Some(sweeper) = st.sweeper.clone() else {
            return;
        };
        (sweeper, st.home.clone(), st.clock.clone())
    };
    // One at a time: a later idle period waits for the sweep of an earlier
    // one and does not exit past it.
    let _one = sweeper.idle.lock().await;
    if sweeper.swept.load(std::sync::atomic::Ordering::Acquire) {
        return;
    }
    let keep = sweeper.keep;
    let early = sweeper.from_ms.saturating_sub(clock.now_ms());
    if early > 0 {
        let sessions = keep_sessions(&state.lock().unwrap());
        let found = tokio::task::spawn_blocking(move || {
            session_migration::pending(&home)
                || !crate::gc::scan_archive(&home, keep.archive).is_empty()
                || !crate::gc::scan_sessions(&home, &sessions, keep.gone, keep.empty).is_empty()
        });
        if !found.await.unwrap_or_default() {
            return;
        }
        clock
            .sleep("sweep-grace", Duration::from_millis(early))
            .await;
    }
    sweeping(&state, move |state| {
        let home = state.lock().unwrap().home.clone();
        crate::gc::log_linked(&home);
        run_session_gc(state, keep.gone, keep.empty, IDLE_SWEEP_MAX_SESSIONS);
        run_session_migration(state, IDLE_SWEEP_MAX_MOVES);
        run_archive_gc(state, keep.archive, IDLE_SWEEP_MAX_ARCHIVED);
    })
    .await;
}

/// Move up to `limit` child session files of earlier versions into the archive.
fn run_session_migration(state: &Shared, limit: usize) {
    let home = state.lock().unwrap().home.clone();
    session_migration::pass(
        &home,
        limit,
        |from, to| std::fs::rename(from, to),
        &mut |move_them| migration_hold(state, move_them),
    );
}

/// One step of the migration ([`session_migration::Hold`]), under the state
/// lock and a pass.
// deferred: listing the archive once per pass outside the lock and re-checking the destination before each move | impact: with a very large archive and a few old files still waiting, each sweep holds the state lock for the time one listing takes | trigger: a report of requests stalling once a minute on a home with a large archive
fn migration_hold(
    state: &Shared,
    step: &mut dyn FnMut(&crate::hosted::Hosted, &HashSet<String>),
) -> bool {
    let st = state.lock().unwrap();
    let Some(_pass) = removals_allowed(&st) else {
        return false;
    };
    let connected = st
        .sessions
        .iter()
        .filter(|(_, s)| s.conn_id.is_some())
        .map(|(sid, _)| sid.clone())
        .collect();
    step(&st.hosted, &connected);
    true
}

/// Most archived files looked at per hold of the state lock.
const ARCHIVE_BATCH: usize = 64;

/// Delete the conversations in the archive past `retention_ms` that nothing
/// keeps, looking at no more than `limit` of the expired ones.
fn run_archive_gc(state: &Shared, retention_ms: u64, limit: usize) {
    let home = state.lock().unwrap().home.clone();
    let mut found = crate::gc::scan_archive(&home, retention_ms);
    // deferred: passing over the files that are always kept before the bound is taken | impact: in a daemon that only ever idles out, 256 expired files that stay (claimed ones) keep the ones after them from being looked at | trigger: a report of expired conversations piling up where pi only runs briefly
    found.truncate(limit);
    remove_conversations(state, &home, &found, retention_ms);
}

/// Delete those of `found` that nothing keeps, a pass for each batch.
fn remove_conversations(state: &Shared, home: &Path, found: &[PathBuf], retention_ms: u64) {
    let mut removed = Vec::new();
    for (i, batch) in found.chunks(ARCHIVE_BATCH).enumerate() {
        if i > 0 {
            crate::gc::pause_between_batches();
        }
        let done = {
            let st = state.lock().unwrap();
            let Some(_pass) = removals_allowed(&st) else {
                break;
            };
            st.hosted.remove_archived(batch, retention_ms)
        };
        match done {
            Ok(names) => removed.extend(names),
            Err(e) => {
                lifecycle::log_line(home, &format!("gc: child conversations kept: {e}"));
                break;
            }
        }
    }
    if !removed.is_empty() {
        lifecycle::log_line(
            home,
            &format!(
                "gc: removed {} child conversation(s): {}",
                removed.len(),
                crate::gc::log_ids(&removed)
            ),
        );
    }
}

/// Run the sweeps: at once the trash, tasks and control records; every tick
/// session directories, then tasks, then control records. Session directories
/// wait for the first tick because the pis of a daemon just started have not
/// reconnected.
pub(super) fn spawn_sweeps(state: &Shared) {
    let (home, clock) = {
        let st = state.lock().unwrap();
        (st.home.clone(), st.clock.clone())
    };
    let keep = Retentions::read(&home);
    let every = crate::gc::interval_ms(keep.shortest());
    let first = every.min(crate::gc::FIRST_SWEEP_MAX_MS);
    state.lock().unwrap().sweeper = Some(Arc::new(Sweeper::new(keep, clock.now_ms() + first)));
    let state = state.clone();
    tokio::spawn(async move {
        sweeping(&state, move |state| {
            let home = state.lock().unwrap().home.clone();
            crate::gc::log_linked(&home);
            crate::gc::empty_trash(&home, || pass(state));
            run_task_gc(state, keep.task);
            run_record_gc(state, Some(keep.parked));
        })
        .await;
        let mut wait = first;
        loop {
            clock.sleep("gc", Duration::from_millis(wait)).await;
            wait = every;
            if state.lock().unwrap().shutdown {
                break;
            }
            sweeping(&state, move |state| {
                let home = state.lock().unwrap().home.clone();
                crate::gc::log_linked(&home);
                prune_claims(&state.lock().unwrap());
                run_session_gc(state, keep.gone, keep.empty, usize::MAX);
                run_session_migration(state, MIGRATION_BATCH);
                run_task_gc(state, keep.task);
                run_record_gc(state, Some(keep.parked));
                run_archive_gc(state, keep.archive, usize::MAX);
            })
            .await;
        }
    });
}

/// Drop the claims that have nothing left to claim.
fn prune_claims(st: &DaemonState) {
    if let Some(_pass) = removals_allowed(st) {
        st.hosted.prune_claims();
    }
}

/// Run a sweep off the async workers: it walks and deletes files.
async fn sweeping(state: &Shared, sweep: impl FnOnce(&Shared) + Send + 'static) {
    let state = state.clone();
    if let Err(e) = tokio::task::spawn_blocking(move || sweep(&state)).await {
        eprintln!("pi-famulus: sweep failed: {e}");
    }
}

/// Most tasks forgotten per hold of the state lock.
const TASK_FORGET_BATCH: usize = 256;

/// What the sweep needs of a task it retires; not the record, whose command
/// can be large.
struct ExpiredTask {
    task_id: String,
    session_id: String,
}

/// The finished tasks to retire: those that ended `retention_ms` ago, then the
/// oldest beyond the per-session and global caps. A task whose process group
/// still has members is never among them.
fn expired_finished_tasks<'a>(
    tasks: impl Iterator<Item = &'a TaskEntry>,
    now: u64,
    retention_ms: u64,
) -> Vec<ExpiredTask> {
    let mut expired: Vec<&TaskRecord> = Vec::new();
    let mut by_session: HashMap<&str, Vec<(u64, &TaskRecord)>> = HashMap::new();
    for e in tasks {
        if e.owns_live_group() || e.record.status == TaskStatus::Running {
            continue;
        }
        let Some(ended_at) = e.record.ended_at else {
            continue;
        };
        if now.saturating_sub(ended_at) >= retention_ms {
            expired.push(&e.record);
        } else {
            by_session
                .entry(e.record.session_id.as_str())
                .or_default()
                .push((ended_at, &e.record));
        }
    }
    let mut kept: Vec<(u64, &TaskRecord)> = Vec::new();
    for mut list in by_session.into_values() {
        list.sort_by_key(|(ended_at, _)| *ended_at);
        let excess = list
            .len()
            .saturating_sub(crate::gc::MAX_FINISHED_TASKS_PER_SESSION);
        expired.extend(list.drain(..excess).map(|(_, r)| r));
        kept.extend(list);
    }
    kept.sort_by_key(|(ended_at, _)| *ended_at);
    let excess = kept.len().saturating_sub(crate::gc::MAX_FINISHED_TASKS);
    expired.extend(kept.into_iter().take(excess).map(|(_, r)| r));
    expired
        .into_iter()
        .map(|r| ExpiredTask {
            task_id: r.task_id.clone(),
            session_id: r.session_id.clone(),
        })
        .collect()
}

/// Delete the files of the tasks past their retention or cap, in every
/// session, and forget them.
fn run_task_gc(state: &Shared, retention_ms: u64) {
    let (home, candidates) = {
        let st = state.lock().unwrap();
        if removals_allowed(&st).is_none() {
            return;
        }
        let expired = expired_finished_tasks(st.registry.tasks.values(), now_ms(), retention_ms);
        (st.home.clone(), expired)
    };
    remove_tasks(state, &home, candidates);
}

/// Delete the files of the tasks chosen, one pass each, and forget them.
fn remove_tasks(state: &Shared, home: &Path, candidates: Vec<ExpiredTask>) {
    if candidates.is_empty() {
        return;
    }
    // Files are deleted with the state lock released. A task is forgotten only
    // once its files are gone; a failed remove is retried on the next sweep.
    let removed: Vec<String> = candidates
        .into_iter()
        .filter(|r| {
            let Some(_pass) = pass(state) else {
                return false;
            };
            // Named from this home, never by the record's stored path: a
            // copied home's records name the other home's files.
            let output = registry::task_output_path(home, &r.session_id, &r.task_id);
            remove_file_if_present(&crate::task::stderr_path_for(&output))
                && remove_file_if_present(&output)
                && remove_file_if_present(&registry::task_json_path(
                    home,
                    &r.session_id,
                    &r.task_id,
                ))
        })
        .map(|r| r.task_id)
        .collect();
    if removed.is_empty() {
        return;
    }
    for (i, batch) in removed.chunks(TASK_FORGET_BATCH).enumerate() {
        if i > 0 {
            crate::gc::pause_between_batches();
        }
        let mut st = state.lock().unwrap();
        for id in batch {
            st.registry.tasks.remove(id);
        }
    }
    lifecycle::log_line(
        home,
        &format!(
            "gc: removed {} finished task(s): {}",
            removed.len(),
            crate::gc::log_ids(&removed)
        ),
    );
}

/// Old prompts looked at between two pauses: each takes the locks by itself.
const ORPHAN_PROMPT_BATCH: usize = 64;

/// Drop the control records past `retention_ms` or over the caps. With no
/// retention, only the caps: as a child is parked or exits.
pub(super) fn run_record_gc(state: &Shared, retention_ms: Option<u64>) {
    let (home, hosted) = {
        let st = state.lock().unwrap();
        (st.home.clone(), st.hosted.clone())
    };
    let mut removed = Vec::new();
    while let Some(_pass) = pass(state) {
        // Not without a retention: that call is made on the async runtime, as
        // one child is parked, and has one batch.
        if retention_ms.is_some() && !removed.is_empty() {
            crate::gc::pause_between_batches();
        }
        let batch = hosted.reclaim_records(retention_ms);
        if batch.is_empty() {
            break;
        }
        removed.extend(batch);
    }
    // The walk of the prompts is left to the sweeps.
    if retention_ms.is_some() {
        let prompts = std::fs::read_dir(home.join("agents").join("prompts"));
        let mut looked = 0usize;
        for entry in prompts.into_iter().flatten().flatten() {
            let path = entry.path();
            let id = path.file_stem().and_then(|s| s.to_str());
            let Some(id) = id.filter(|_| path.extension().is_some_and(|e| e == "md")) else {
                continue;
            };
            if !crate::gc::prompt_is_old(&path) {
                continue;
            }
            looked += 1;
            if looked.is_multiple_of(ORPHAN_PROMPT_BATCH) {
                crate::gc::pause_between_batches();
            }
            if let Some(_pass) = pass(state) {
                hosted.remove_orphan_prompt(id);
            }
        }
    }
    if !removed.is_empty() {
        lifecycle::log_line(
            &home,
            &format!(
                "gc: removed {} parked agent(s): {}",
                removed.len(),
                crate::gc::log_ids(&removed)
            ),
        );
    }
}

/// Remove a file, treating "already gone" as success.
fn remove_file_if_present(path: &Path) -> bool {
    match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Most session removals committed per hold of the state lock.
const SESSION_COMMIT_BATCH: usize = 256;

/// The sessions whose directories stay whatever their age: connected, or with
/// a running task, a live process group or a live child.
fn keep_sessions(st: &DaemonState) -> HashSet<String> {
    let mut keep = sessions_with_work(st);
    keep.extend(
        st.sessions
            .iter()
            .filter(|(_, s)| s.conn_id.is_some())
            .map(|(sid, _)| sid.clone()),
    );
    keep
}

/// The point where a session removal becomes real. Under the state lock, so a
/// Hello lands wholly before or after it: each candidate of the scan that
/// began at `since` (`activity_seq` then) has its directory renamed into the
/// trash, to be deleted off the lock, and the session and its tasks leave
/// memory. Returns the ids removed.
///
/// Spared: a session that connected or disconnected after `since` (one no
/// longer in memory may have, if any evicted since did), one connected or with
/// work, one whose pi is alive, and one whose agent records changed since the
/// scan found no wake owed (a later sweep reads them again).
///
/// A pi outside this lock may write between those looks and the rename, so the
/// directory is looked at once more where it then is, and put back if an owner
/// appeared or the records changed. One that cannot be put back stays in the
/// trash, not to be emptied, and is added to `stranded`. Why a directory could
/// not be moved there at all is added to `unmoved`.
fn commit_session_removals(
    st: &mut DaemonState,
    batch: &[crate::gc::Candidate],
    since: u64,
    stranded: &mut Vec<PathBuf>,
    unmoved: &mut Vec<std::io::Error>,
) -> Vec<String> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    #[cfg(test)]
    st.gc_batches.push(batch.len());
    let trash = crate::gc::trash_dir(&st.home);
    let Some(_pass) = removals_allowed(st).filter(|_| !crate::gc::is_link(&trash)) else {
        return Vec::new();
    };
    // deferred: the hosted lock is taken for this look and let go before the renames of the batch, so a child started from the CLI for a disconnected session in between can have its session directory removed | impact: that session's records and events are lost, not the child's conversation | trigger: a report of a session directory lost while its child was being opened from `top`
    let keep = keep_sessions(st);
    let mut removed = Vec::new();
    for c in batch {
        let seen_since = st
            .sessions
            .get(&c.sid)
            .map_or(st.evicted_activity, |s| s.activity)
            > since;
        // The owner before the records: a pi records a wake before it lets go
        // of its marker.
        if seen_since
            || keep.contains(&c.sid)
            || crate::gc::owner_alive(&c.path)
            || !c.records_unchanged_at(&c.path)
        {
            continue;
        }
        #[cfg(test)]
        if let Some(hook) = &st.gc_hook {
            hook(GcPoint::BeforeRename, &c.path);
        }
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("{}-{seq}", now_ms());
        // Held: another sweep may be emptying the trash.
        let held = trash.join(format!("{}{}-{name}", crate::gc::HELD_PREFIX, c.sid));
        if let Err(e) = std::fs::rename(&c.path, &held) {
            unmoved.push(e);
            continue;
        }
        #[cfg(test)]
        if let Some(hook) = &st.gc_hook {
            hook(GcPoint::AfterRename, &c.path);
        }
        if !crate::gc::owner_alive(&held) && c.records_unchanged_at(&held) {
            // A failure leaves it held: on disk, never overwritten.
            let _ = std::fs::rename(&held, trash.join(name));
            removed.push(c.sid.clone());
        } else if std::fs::rename(&held, &c.path).is_err() {
            // The rename replaces no directory that holds anything.
            stranded.push(held);
        }
    }
    if !removed.is_empty() {
        let gone: HashSet<&String> = removed.iter().collect();
        st.registry
            .tasks
            .retain(|_, e| !gone.contains(&e.record.session_id));
        st.sessions.retain(|sid, _| !gone.contains(sid));
    }
    removed
}

/// Remove the gone sessions past their retention or cap, at most `limit` of
/// them: scan without the state lock, commit in batches under it, delete
/// without it.
pub(super) fn run_session_gc(
    state: &Shared,
    retention_ms: u64,
    empty_retention_ms: u64,
    limit: usize,
) {
    let (home, keep, since) = {
        let mut st = state.lock().unwrap();
        prune_sessions(&mut st);
        if removals_allowed(&st).is_none() || crate::gc::is_link(&crate::gc::trash_dir(&st.home)) {
            return;
        }
        (st.home.clone(), keep_sessions(&st), st.activity_seq)
    };
    let mut found = crate::gc::scan_sessions(&home, &keep, retention_ms, empty_retention_ms);
    found.truncate(limit);
    // Without it every rename fails and the sessions stay.
    let _ = std::fs::create_dir_all(crate::gc::trash_dir(&home));
    let mut removed = Vec::new();
    let mut stranded = Vec::new();
    let mut unmoved = Vec::new();
    for (i, batch) in found.chunks(SESSION_COMMIT_BATCH).enumerate() {
        if i > 0 {
            crate::gc::pause_between_batches();
        }
        let mut st = state.lock().unwrap();
        removed.extend(commit_session_removals(
            &mut st,
            batch,
            since,
            &mut stranded,
            &mut unmoved,
        ));
    }
    if let Some(first) = unmoved.first() {
        lifecycle::log_line(
            &home,
            &format!(
                "gc: {} session directories could not be moved to the trash: {first}",
                unmoved.len()
            ),
        );
    }
    for held in stranded {
        lifecycle::log_line(
            &home,
            &format!(
                "gc: a session directory written to as it was removed is left in the trash: {}",
                held.display()
            ),
        );
    }
    crate::gc::empty_trash(&home, || pass(state));
    if let Some(sweeper) = &state.lock().unwrap().sweeper {
        sweeper
            .swept
            .store(true, std::sync::atomic::Ordering::Release);
    }
    if removed.is_empty() {
        return;
    }
    removed.sort();
    lifecycle::log_line(
        &home,
        &format!(
            "gc: removed {} gone session(s): {}",
            removed.len(),
            crate::gc::log_ids(&removed)
        ),
    );
    // A backlog removes thousands: the event names a few of them.
    crate::events::emit(
        &home,
        None,
        "session.gc",
        None,
        serde_json::json!({
            "removed": &removed[..removed.len().min(crate::gc::LOG_IDS)],
            "removed_count": removed.len(),
            "retention_ms": retention_ms,
        }),
    );
}

/// Where the test hook of a session removal is called.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum GcPoint {
    BeforeRename,
    AfterRename,
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A daemon state over a home of its own, removed when dropped.
    struct Fixture {
        home: PathBuf,
        state: Shared,
        /// Task ages count from here, so that making many does not reorder them.
        now: u64,
    }

    impl Fixture {
        fn new(tag: &str) -> Fixture {
            let home = std::env::temp_dir()
                .join(format!("pi-famulus-retention-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&home);
            std::fs::create_dir_all(home.join("sessions")).unwrap();
            let state = Arc::new(Mutex::new(DaemonState::new(
                home.clone(),
                Registry::new(home.clone()),
                false,
            )));
            Fixture {
                home,
                state,
                now: now_ms(),
            }
        }

        /// A finished task with its three files, ended `age_ms` ago.
        fn task(&self, sid: &str, task_id: &str, age_ms: u64) {
            let output = registry::task_output_path(&self.home, sid, task_id);
            std::fs::create_dir_all(output.parent().unwrap()).unwrap();
            let ended = self.now - age_ms;
            let record: TaskRecord = serde_json::from_value(serde_json::json!({
                "task_id": task_id, "session_id": sid, "kind": "shell",
                "command": "true", "cwd": "/", "pid": 0, "status": "completed",
                "started_at": ended, "ended_at": ended,
                "output_path": output.to_string_lossy(), "output_size": 0,
            }))
            .unwrap();
            for path in [
                crate::task::stderr_path_for(&output),
                output.clone(),
                registry::task_json_path(&self.home, sid, task_id),
            ] {
                std::fs::write(path, "").unwrap();
            }
            let out = Arc::new(Mutex::new(task::OutputState::new(None, 0)));
            self.state
                .lock()
                .unwrap()
                .registry
                .tasks
                .insert(task_id.into(), TaskEntry::bare(record, out));
        }

        /// The files left under `sessions/<sid>/tasks/`.
        fn task_files(&self, sid: &str) -> usize {
            std::fs::read_dir(self.home.join("sessions").join(sid).join("tasks"))
                .map_or(0, |d| d.count())
        }

        fn has_task(&self, task_id: &str) -> bool {
            self.state
                .lock()
                .unwrap()
                .registry
                .tasks
                .contains_key(task_id)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    const HOUR: u64 = 3_600_000;

    #[test]
    fn a_conversation_retention_below_a_day_is_not_taken() {
        let fx = Fixture::new("short-archive");
        let read = |value: &str| {
            let config = format!(r#"{{"subagentSessionRetention":"{value}"}}"#);
            std::fs::write(fx.home.join("config.json"), config).unwrap();
            Retentions::read(&fx.home).archive
        };
        for value in ["60", "2m", "23h"] {
            let default = crate::gc::DEFAULT_SUBAGENT_SESSION_RETENTION_MS;
            assert_eq!(read(value), default, "{value}");
        }
        for (value, ms) in [
            ("1d", 24 * HOUR),
            ("24h", 24 * HOUR),
            ("60d", 60 * 24 * HOUR),
        ] {
            assert_eq!(read(value), ms, "{value}");
        }
    }

    #[test]
    fn finished_tasks_beyond_the_caps_go_oldest_first() {
        let fx = Fixture::new("task-caps");
        // 520 in one session, which its own cap brings to 500; with the four
        // others' 1,600 that is 100 more than the global cap, and the oldest
        // of all are in the first of those.
        for i in 0..520u64 {
            fx.task("big", &format!("sh_big{i:04}"), 1_000 + i);
        }
        for s in 0..4u64 {
            for i in 0..400u64 {
                let age = (4 - s) * 100_000 - i;
                fx.task(&format!("s{s}"), &format!("sh_{s}_{i:04}"), age);
            }
        }
        fx.task("old", "sh_expired", 25 * HOUR);
        run_task_gc(&fx.state, 24 * HOUR);
        assert_eq!(fx.task_files("old"), 0);
        assert_eq!(fx.task_files("big"), 500 * 3);
        assert!(!fx.has_task("sh_big0519"), "the oldest of its session");
        assert!(fx.has_task("sh_big0000"));
        assert_eq!(fx.task_files("s0"), 300 * 3);
        assert!(!fx.has_task("sh_0_0099"));
        assert!(fx.has_task("sh_0_0100"));
        assert_eq!(fx.state.lock().unwrap().registry.tasks.len(), 2_000);
    }

    /// A home copied from another one holds records that still name the
    /// other's files.
    #[test]
    fn a_task_is_removed_from_this_home_whatever_its_record_names() {
        let fx = Fixture::new("task-copied");
        fx.task("s", "sh_1", 25 * HOUR);
        let other = fx.home.join("other");
        std::fs::create_dir_all(&other).unwrap();
        let named = other.join("sh_1.output");
        let theirs = [crate::task::stderr_path_for(&named), named.clone()];
        for path in &theirs {
            std::fs::write(path, "theirs").unwrap();
        }
        fx.state
            .lock()
            .unwrap()
            .registry
            .tasks
            .get_mut("sh_1")
            .unwrap()
            .record
            .output_path = named.to_string_lossy().into_owned();
        run_task_gc(&fx.state, 24 * HOUR);
        assert!(!fx.has_task("sh_1"));
        for path in &theirs {
            assert!(path.exists(), "removed {}", path.display());
        }
        assert_eq!(fx.task_files("s"), 0);
    }

    const MINUTE: u64 = 60_000;

    /// Date `path` and everything in it `age_ms` ago.
    fn set_age(path: &Path, age_ms: u64) {
        if path.is_dir() {
            for entry in std::fs::read_dir(path).unwrap() {
                set_age(&entry.unwrap().path(), age_ms);
            }
        }
        std::fs::File::open(path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_millis(age_ms))
            .unwrap();
    }

    impl Fixture {
        fn dir(&self, sid: &str) -> PathBuf {
            self.home.join("sessions").join(sid)
        }

        /// A gone session with nothing but its event log, last written
        /// `age_ms` ago.
        fn empty_session(&self, sid: &str, age_ms: u64) {
            std::fs::create_dir_all(self.dir(sid)).unwrap();
            std::fs::write(self.dir(sid).join("events.jsonl"), "").unwrap();
            set_age(&self.dir(sid), age_ms);
        }

        /// One with a file under `tasks/`.
        fn session(&self, sid: &str, age_ms: u64) {
            std::fs::create_dir_all(self.dir(sid).join("tasks")).unwrap();
            std::fs::write(self.dir(sid).join("tasks/sh_1.output"), "x").unwrap();
            set_age(&self.dir(sid), age_ms);
        }

        fn agent_record(&self, sid: &str, status: &str, wake_due: bool) {
            let agents = self.dir(sid).join("agents");
            std::fs::create_dir_all(&agents).unwrap();
            let record = serde_json::json!({
                "child_id": "ch_1", "session_id": sid, "status": status, "wake_due": wake_due,
            });
            std::fs::write(agents.join("ch_1.json"), record.to_string()).unwrap();
        }

        fn owner(&self, sid: &str, marker: &str) {
            std::fs::write(self.dir(sid).join("owner.json"), marker).unwrap();
        }

        /// The session directories left.
        fn sessions(&self) -> Vec<String> {
            let mut left: Vec<String> = std::fs::read_dir(self.home.join("sessions"))
                .unwrap()
                .map(|d| d.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            left.sort();
            left
        }

        fn count(&self, prefix: &str) -> usize {
            self.sessions()
                .iter()
                .filter(|sid| sid.starts_with(prefix))
                .count()
        }

        fn sweep(&self) {
            run_session_gc(&self.state, 24 * HOUR, 5 * MINUTE, usize::MAX);
        }

        fn scan(&self) -> (Vec<crate::gc::Candidate>, u64) {
            let since = self.state.lock().unwrap().activity_seq;
            let found =
                crate::gc::scan_sessions(&self.home, &HashSet::new(), 24 * HOUR, 5 * MINUTE);
            std::fs::create_dir_all(crate::gc::trash_dir(&self.home)).unwrap();
            (found, since)
        }

        fn commit(&self, found: &[crate::gc::Candidate], since: u64) -> Vec<String> {
            commit_session_removals(
                &mut self.state.lock().unwrap(),
                found,
                since,
                &mut Vec::new(),
                &mut Vec::new(),
            )
        }

        fn visit(&self, sid: &str, conn_id: Option<u64>) {
            let mut st = self.state.lock().unwrap();
            st.activity_seq += 1;
            let activity = st.activity_seq;
            st.sessions.insert(
                sid.into(),
                SessionEntry {
                    pi_pid: 1,
                    conn_id,
                    cwd: None,
                    extension_version: None,
                    protocol: None,
                    connected_at: 1,
                    last_seen: 1,
                    activity,
                    ended_clean: false,
                },
            );
        }
    }

    fn dead_pid() -> u32 {
        let mut child = crate::sys::command_std("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    #[test]
    fn one_sweep_brings_a_backlog_within_the_caps_and_retentions() {
        let fx = Fixture::new("backlog");
        // Left by an earlier daemon, expired.
        for i in 0..40 {
            fx.empty_session(&format!("expired-empty-{i:02}"), 6 * MINUTE);
            fx.session(&format!("expired-full-{i:02}"), 25 * HOUR);
        }
        // Within their retention but over the caps; the higher the number the
        // older.
        for i in 0..300u64 {
            fx.empty_session(&format!("empty-{i:04}"), MINUTE + i * 500);
        }
        for i in 0..2_050u64 {
            fx.session(&format!("full-{i:04}"), HOUR + i * 1_000);
        }
        fx.sweep();
        assert_eq!(fx.count("expired-"), 0);
        assert_eq!(fx.count("empty-"), 256);
        assert_eq!(fx.count("full-"), 2_000);
        assert!(fx.dir("empty-0255").exists() && !fx.dir("empty-0256").exists());
        assert!(fx.dir("full-1999").exists() && !fx.dir("full-2000").exists());
        assert_eq!(
            std::fs::read_dir(crate::gc::trash_dir(&fx.home))
                .unwrap()
                .count(),
            0
        );
    }

    #[test]
    fn a_commit_takes_at_most_256_sessions_per_hold_of_the_state_lock() {
        let fx = Fixture::new("batches");
        for i in 0..3_000 {
            fx.empty_session(&format!("s{i:04}"), 6 * MINUTE);
        }
        fx.sweep();
        assert!(fx.sessions().is_empty());
        let batches = fx.state.lock().unwrap().gc_batches.clone();
        assert!(batches.iter().all(|&n| n <= 256), "{batches:?}");
        assert_eq!(batches.iter().sum::<usize>(), 3_000);
    }

    #[test]
    fn recent_activity_deep_in_the_directory_keeps_a_session() {
        let fx = Fixture::new("activity");
        fx.session("s", 25 * HOUR);
        std::fs::write(fx.dir("s").join("tasks/sh_1.output"), "more").unwrap();
        fx.sweep();
        assert_eq!(fx.sessions(), ["s"]);
    }

    #[test]
    fn a_session_connected_or_with_work_is_never_removed() {
        let fx = Fixture::new("in-use");
        for sid in ["connected", "running", "child", "gone"] {
            fx.session(sid, 25 * HOUR);
        }
        fx.visit("connected", Some(7));
        {
            let mut st = fx.state.lock().unwrap();
            let output = Arc::new(Mutex::new(task::OutputState::new(None, 0)));
            let record: TaskRecord = serde_json::from_value(serde_json::json!({
                "task_id": "sh_run", "session_id": "running", "kind": "shell",
                "command": "true", "cwd": "/", "pid": 0, "status": "running",
                "started_at": 1, "output_path": "/nowhere", "output_size": 0,
            }))
            .unwrap();
            st.registry
                .tasks
                .insert("sh_run".into(), TaskEntry::bare(record, output));
            st.hosted.insert_warm_for_test("ch_warm", "child");
        }
        fx.sweep();
        assert_eq!(fx.sessions(), ["child", "connected", "running"]);
    }

    #[test]
    fn a_session_that_connects_after_the_scan_stays() {
        let fx = Fixture::new("connects");
        for sid in ["back", "visited", "gone"] {
            fx.session(sid, 25 * HOUR);
        }
        let (found, since) = fx.scan();
        assert_eq!(found.len(), 3);
        fx.visit("back", Some(7));
        // Came and went between the two looks.
        fx.visit("visited", None);
        assert_eq!(fx.commit(&found, since), ["gone"]);
        assert_eq!(fx.sessions(), ["back", "visited"]);
    }

    #[test]
    fn a_visit_that_memory_has_since_forgotten_still_spares_the_session() {
        let fx = Fixture::new("forgotten");
        fx.session("visited", 25 * HOUR);
        let (found, since) = fx.scan();
        fx.visit("visited", None);
        for i in 0..DISCONNECTED_SESSIONS_MEM_MAX {
            fx.visit(&format!("later-{i}"), None);
        }
        {
            let mut st = fx.state.lock().unwrap();
            for (sid, s) in st.sessions.iter_mut() {
                s.last_seen = u64::from(sid != "visited") + 1;
            }
            prune_sessions(&mut st);
            assert!(!st.sessions.contains_key("visited"));
        }
        assert!(fx.commit(&found, since).is_empty());
    }

    #[test]
    fn a_session_whose_pi_may_be_alive_stays() {
        let fx = Fixture::new("owner");
        for sid in ["alive", "dead", "garbled", "half"] {
            fx.session(sid, 25 * HOUR);
        }
        let marker =
            |pid: u32| format!(r#"{{"pid":{pid},"started_at":1,"extension_version":"9.9.9"}}"#);
        fx.owner("alive", &marker(std::process::id()));
        fx.owner("dead", &marker(dead_pid()));
        fx.owner("garbled", r#"{"pid":0}"#);
        fx.owner("half", r#"{"pi"#);
        for sid in ["alive", "dead", "garbled", "half"] {
            set_age(&fx.dir(sid), 25 * HOUR);
        }
        fx.sweep();
        assert_eq!(fx.sessions(), ["alive", "garbled", "half"]);
    }

    #[test]
    fn a_session_that_owes_a_wake_stays_past_every_retention_and_cap() {
        let fx = Fixture::new("wake");
        fx.session("owes", 90 * 24 * HOUR);
        fx.agent_record("owes", "completed", true);
        fx.session("told", 90 * 24 * HOUR);
        fx.agent_record("told", "completed", false);
        fx.session("busy", 90 * 24 * HOUR);
        fx.agent_record("busy", "running", true);
        for sid in ["owes", "told", "busy"] {
            set_age(&fx.dir(sid), 90 * 24 * HOUR);
        }
        fx.sweep();
        assert_eq!(fx.sessions(), ["owes"]);
    }

    #[test]
    fn a_session_that_owes_a_wake_does_not_count_toward_the_cap() {
        let fx = Fixture::new("wake-cap");
        // 2,002 with content inside the retention: the oldest and the newest
        // owe, so 2,000 count and none goes; one more and the oldest that
        // owes nothing goes.
        for i in 0..2_002u64 {
            fx.session(&format!("s{i:04}"), HOUR + i * 1_000);
        }
        for sid in ["s0000", "s2001"] {
            fx.agent_record(sid, "failed", true);
        }
        set_age(&fx.dir("s0000"), HOUR);
        set_age(&fx.dir("s2001"), 2 * HOUR);
        fx.sweep();
        assert_eq!(fx.sessions().len(), 2_002);
        fx.session("s-new", MINUTE);
        fx.sweep();
        assert_eq!(fx.sessions().len(), 2_002);
        assert!(fx.dir("s2001").exists());
        assert!(!fx.dir("s2000").exists(), "the oldest that owes nothing");
    }

    #[test]
    fn a_wake_recorded_between_scan_and_commit_spares_the_session() {
        let fx = Fixture::new("late-wake");
        fx.session("late", 25 * HOUR);
        fx.session("gone", 25 * HOUR);
        let (found, since) = fx.scan();
        fx.agent_record("late", "completed", true);
        assert_eq!(fx.commit(&found, since), ["gone"]);
        assert_eq!(fx.sessions(), ["late"]);
    }

    #[test]
    fn a_session_whose_records_were_just_written_waits_for_a_later_sweep() {
        let fx = Fixture::new("fresh-records");
        fx.session("s", MINUTE);
        fx.agent_record("s", "completed", false);
        // No retention, so only the age of `agents/` can spare it.
        run_session_gc(&fx.state, 0, 0, usize::MAX);
        assert_eq!(fx.sessions(), ["s"]);
        set_age(&fx.dir("s"), MINUTE);
        run_session_gc(&fx.state, 0, 0, usize::MAX);
        assert!(fx.sessions().is_empty());
    }

    /// Something writes to the session just as it is being removed.
    fn write_at(point: GcPoint, at: GcPoint, dir: &Path) {
        if point == at {
            std::fs::create_dir_all(dir.join("agents")).unwrap();
            std::fs::write(dir.join("agents/ch_2.json"), "{}").unwrap();
        }
    }

    #[test]
    fn a_directory_written_to_before_its_rename_is_put_back() {
        let fx = Fixture::new("put-back");
        fx.session("s", 25 * HOUR);
        fx.state.lock().unwrap().gc_hook =
            Some(|point, dir| write_at(point, GcPoint::BeforeRename, dir));
        fx.sweep();
        assert_eq!(fx.sessions(), ["s"]);
        assert!(fx.dir("s").join("tasks/sh_1.output").exists());
        assert!(fx.dir("s").join("agents/ch_2.json").exists());
    }

    /// The mutex is not fair, so a sweep that takes it again at once would
    /// keep a waiting request out until its last batch.
    #[test]
    fn a_waiting_request_gets_in_between_two_batches_of_a_sweep() {
        const BATCHES: usize = 16;
        let fx = Fixture::new("batch-gap");
        for i in 0..BATCHES * SESSION_COMMIT_BATCH {
            fx.empty_session(&format!("s{i}"), HOUR);
        }
        let state = fx.state.clone();
        // How many batches were committed when it first got in after one.
        let waiter = std::thread::spawn(move || loop {
            let committed = state.lock().unwrap().gc_batches.len();
            if committed > 0 {
                return committed;
            }
        });

        fx.sweep();

        let committed = waiter.join().unwrap();
        assert!(committed < BATCHES, "kept out until batch {committed}");
    }

    #[test]
    fn a_directory_that_cannot_be_put_back_is_left_in_the_trash() {
        let fx = Fixture::new("stranded");
        fx.session("s", 25 * HOUR);
        // Written before the rename, and its path made anew after it.
        fx.state.lock().unwrap().gc_hook = Some(|point, dir| {
            write_at(point, GcPoint::BeforeRename, dir);
            write_at(point, GcPoint::AfterRename, dir);
        });
        fx.sweep();
        fx.state.lock().unwrap().gc_hook = None;
        fx.sweep();
        let held: Vec<PathBuf> = std::fs::read_dir(crate::gc::trash_dir(&fx.home))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(held.len(), 1);
        assert!(held[0].join("tasks/sh_1.output").exists());
        let log = std::fs::read_to_string(fx.home.join("manager.log")).unwrap();
        assert!(log.contains("left in the trash"), "{log}");
    }

    #[test]
    fn sessions_that_cannot_be_moved_are_logged_once_a_sweep() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: a plain query.
        if unsafe { libc::geteuid() } == 0 {
            return; // root ignores directory modes
        }
        let fx = Fixture::new("unmovable");
        for sid in ["a", "b", "c"] {
            fx.session(sid, 25 * HOUR);
        }
        let mode = |mode: u32| {
            let sessions = fx.home.join("sessions");
            std::fs::set_permissions(sessions, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        mode(0o500);
        fx.sweep();
        mode(0o700);

        assert_eq!(fx.sessions(), ["a", "b", "c"]);
        let log = std::fs::read_to_string(fx.home.join("manager.log")).unwrap_or_default();
        let lines: Vec<&str> = log
            .lines()
            .filter(|line| line.contains("could not be moved"))
            .collect();
        assert_eq!(lines.len(), 1, "{log}");
        let said = "gc: 3 session directories could not be moved to the trash: ";
        assert!(lines[0].contains(said), "{log}");
        assert!(lines[0].contains("denied"), "{log}");
    }

    #[test]
    fn a_session_that_cannot_be_read_stays_and_is_logged_once() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: a plain query.
        if unsafe { libc::geteuid() } == 0 {
            return; // root ignores directory modes
        }
        let fx = Fixture::new("unreadable");
        let mode = |sid: &str, mode: u32| {
            std::fs::set_permissions(fx.dir(sid), std::fs::Permissions::from_mode(mode)).unwrap()
        };
        for sid in ["a", "b", "gone"] {
            fx.session(sid, 25 * HOUR);
        }
        mode("a", 0o000);
        mode("b", 0o000);
        fx.sweep();
        mode("a", 0o700);
        mode("b", 0o700);
        assert_eq!(fx.sessions(), ["a", "b"]);
        let log = std::fs::read_to_string(fx.home.join("manager.log")).unwrap();
        assert_eq!(
            log.matches("gc: kept 2 session(s) it could not read")
                .count(),
            1,
            "{log}"
        );
    }

    #[test]
    fn no_session_is_removed_while_removals_are_held() {
        let fx = Fixture::new("session-held");
        fx.session("s", 25 * HOUR);
        let (found, since) = fx.scan();
        fx.state.lock().unwrap().hold_idle = true;
        assert!(fx.commit(&found, since).is_empty());
        fx.sweep();
        assert_eq!(fx.sessions(), ["s"]);
    }

    /// A home with `write`'s records in it, then a daemon state loading them.
    fn with_records(tag: &str, write: impl FnOnce(&Path)) -> Fixture {
        let mut fx = Fixture::new(tag);
        std::fs::create_dir_all(fx.home.join("agents/prompts")).unwrap();
        write(&fx.home);
        fx.restart();
        fx
    }

    /// A control record parked `age_ms` ago.
    fn record(home: &Path, id: &str, parent: &str, age_ms: u64) {
        let record = serde_json::json!({
            "child_id": id, "parent_session": parent, "run_id": "r", "name": id,
            "token": "t", "argv": ["pi"], "cwd": "/", "residency": "parked",
            "activity": "idle", "driver": "parent", "session_file": null,
            "pi_session_id": null, "cache_expires_at": null, "last_text": "",
            "idle_since": now_ms() - age_ms,
        });
        std::fs::write(
            home.join("agents").join(format!("{id}.json")),
            record.to_string(),
        )
        .unwrap();
    }

    fn prompt(home: &Path, id: &str, age_ms: u64) {
        let path = home.join("agents/prompts").join(format!("{id}.md"));
        std::fs::write(&path, "p").unwrap();
        set_age(&path, age_ms);
    }

    impl Fixture {
        /// Start over on the same home, as a new daemon does.
        fn restart(&mut self) {
            self.state = Arc::new(Mutex::new(DaemonState::new(
                self.home.clone(),
                Registry::new(self.home.clone()),
                false,
            )));
        }

        fn records(&self) -> Vec<String> {
            self.listed("agents", ".json")
        }

        fn prompts(&self) -> Vec<String> {
            self.listed("agents/prompts", ".md")
        }

        fn listed(&self, dir: &str, ext: &str) -> Vec<String> {
            let mut ids: Vec<String> = std::fs::read_dir(self.home.join(dir))
                .unwrap()
                .filter_map(|e| {
                    let name = e.unwrap().file_name().to_string_lossy().into_owned();
                    name.strip_suffix(ext).map(str::to_string)
                })
                .collect();
            ids.sort();
            ids
        }

        fn record_sweep(&self) {
            run_record_gc(&self.state, Some(24 * HOUR));
        }
    }

    #[test]
    fn one_sweep_brings_the_control_records_within_the_caps_and_retention() {
        let fx = with_records("records", |home| {
            // 70 of one parent, over its 64; with 50 each of four others,
            // 264 in all, over 256. The higher the number the older.
            for i in 0..70u64 {
                record(home, &format!("ch_a{i:03}"), "a", HOUR + i * 1_000);
            }
            for p in 0..4u64 {
                for i in 0..50u64 {
                    let age = 2 * HOUR + p * 100_000 + i * 1_000;
                    record(home, &format!("ch_b{p}{i:02}"), &format!("b{p}"), age);
                }
            }
            record(home, "ch_expired", "c", 25 * HOUR);
            prompt(home, "ch_expired", HOUR);
            std::fs::write(home.join("agents/ch_broken.json"), "{").unwrap();
            prompt(home, "ch_broken", HOUR);
            prompt(home, "ch_orphan", HOUR);
            prompt(home, "ch_spawning", MINUTE);
        });
        fx.record_sweep();
        let records = fx.records();
        assert_eq!(records.len(), 256 + 1, "and the unreadable one");
        assert!(!records.contains(&"ch_expired".to_string()));
        assert!(records.contains(&"ch_broken".to_string()));
        assert_eq!(records.iter().filter(|r| r.starts_with("ch_a")).count(), 64);
        assert!(records.contains(&"ch_a063".to_string()));
        assert!(!records.contains(&"ch_a064".to_string()));
        // The eight over the global cap are the longest parked of all.
        assert!(!records.contains(&"ch_b342".to_string()));
        assert!(records.contains(&"ch_b341".to_string()));
        assert_eq!(fx.prompts(), ["ch_broken", "ch_spawning"]);
    }

    #[test]
    fn a_record_keeps_its_age_across_restarts() {
        let mut fx = with_records("record-age", |home| {
            // Written by a version that recorded no time: the mtime stands in.
            record(home, "ch_old", "p", 0);
            let path = home.join("agents/ch_old.json");
            let mut old: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            old.as_object_mut().unwrap().remove("idle_since");
            std::fs::write(&path, old.to_string()).unwrap();
            set_age(&path, 25 * HOUR);
        });
        // Loading rewrote it; the next daemon still knows how old it is.
        fx.restart();
        fx.record_sweep();
        assert!(fx.records().is_empty());
    }

    #[test]
    fn the_record_of_a_child_with_a_process_or_a_user_stays() {
        let fx = with_records("record-live", |home| {
            record(home, "ch_claimed", "p", 25 * HOUR);
            record(home, "ch_gone", "p", 25 * HOUR);
        });
        {
            let st = fx.state.lock().unwrap();
            st.hosted.insert_warm_for_test("ch_warm", "p");
            let path = fx.home.join("agents/ch_claimed.json");
            let mut claimed: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            claimed["session_file"] = "/s.jsonl".into();
            std::fs::write(&path, claimed.to_string()).unwrap();
        }
        let mut fx = fx;
        fx.restart();
        {
            let st = fx.state.lock().unwrap();
            st.hosted.insert_warm_for_test("ch_warm", "p");
            assert!(st
                .hosted
                .open_session(1, "user", "/s.jsonl", false)
                .is_some());
        }
        run_record_gc(&fx.state, Some(0));
        assert_eq!(fx.records(), ["ch_claimed"]);
        assert_eq!(
            fx.state.lock().unwrap().hosted.all_warm_for_test(),
            ["ch_warm"]
        );
    }

    /// Parked, its process not yet exited and read: neither its age nor a cap
    /// takes the record.
    #[test]
    fn the_record_of_a_parked_child_with_a_process_stays() {
        let fx = with_records("record-unexited", |home| {
            for i in 0..=64u64 {
                record(home, &format!("ch_{i:03}"), "p", HOUR + i * 1_000);
            }
            for i in 0..=192u64 {
                record(
                    home,
                    &format!("ch_q{i:03}"),
                    &format!("q{}", i / 60),
                    HOUR / 2,
                );
            }
        });
        // The longest parked: first to go by the parent's cap and the global one.
        fx.state
            .lock()
            .unwrap()
            .hosted
            .set_pid_for_test("ch_064", std::process::id());
        run_record_gc(&fx.state, None);
        let records = fx.records();
        assert_eq!(records.len(), 257, "{records:?}");
        assert!(records.contains(&"ch_064".to_string()), "taken by a cap");
        run_record_gc(&fx.state, Some(0));
        assert_eq!(fx.records(), ["ch_064"], "taken by age");
    }

    #[test]
    fn no_record_is_removed_while_removals_are_held() {
        let fx = with_records("record-held", |home| {
            record(home, "ch_old", "p", 25 * HOUR);
            prompt(home, "ch_orphan", HOUR);
        });
        fx.state.lock().unwrap().hold_idle = true;
        fx.record_sweep();
        assert_eq!(fx.records(), ["ch_old"]);
        assert_eq!(fx.prompts(), ["ch_orphan"]);
    }

    /// Put `to`, inside the fixture's home, where `from` is, keeping what was
    /// there at `to`.
    fn link_away(home: &Path, from: &str, to: &str) {
        let (from, to) = (home.join(from), home.join(to));
        if from.exists() {
            std::fs::rename(&from, &to).unwrap();
        } else {
            std::fs::create_dir_all(&to).unwrap();
        }
        std::os::unix::fs::symlink(&to, &from).unwrap();
    }

    #[test]
    fn nothing_leaves_or_enters_a_linked_trash() {
        let fx = Fixture::new("trash-link");
        fx.session("s", 25 * HOUR);
        link_away(&fx.home, "trash", "elsewhere");
        std::fs::write(fx.home.join("elsewhere/mine"), "x").unwrap();
        fx.sweep();
        crate::gc::empty_trash(&fx.home, || Some(()));
        assert_eq!(fx.sessions(), ["s"]);
        let left: Vec<_> = std::fs::read_dir(fx.home.join("elsewhere"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["mine"]);
        crate::gc::log_linked(&fx.home);
        let log = std::fs::read_to_string(fx.home.join("manager.log")).unwrap();
        assert_eq!(log.matches("is a link").count(), 1, "{log}");
    }

    #[test]
    fn a_trash_linked_after_the_scan_takes_no_session() {
        let fx = Fixture::new("trash-late-link");
        fx.session("s", 25 * HOUR);
        let (found, since) = fx.scan();
        link_away(&fx.home, "trash", "elsewhere");
        assert!(fx.commit(&found, since).is_empty());
        assert_eq!(fx.sessions(), ["s"]);
        assert_eq!(
            std::fs::read_dir(fx.home.join("elsewhere"))
                .unwrap()
                .count(),
            0
        );
    }

    #[test]
    fn prompts_in_a_linked_directory_stay() {
        let fx = with_records("prompts-link", |home| {
            record(home, "ch_old", "p", 25 * HOUR);
            prompt(home, "ch_old", HOUR);
            prompt(home, "ch_orphan", HOUR);
        });
        // Linked after the daemon loaded, as between a scan and a removal.
        link_away(&fx.home, "agents/prompts", "elsewhere");
        fx.record_sweep();
        fx.state
            .lock()
            .unwrap()
            .hosted
            .remove_orphan_prompt("ch_orphan");
        assert!(fx.records().is_empty(), "the record is the daemon's");
        assert_eq!(fx.prompts(), ["ch_old", "ch_orphan"]);
    }

    #[tokio::test]
    async fn the_sweep_before_an_idle_exit_takes_at_most_256_sessions() {
        let fx = Fixture::new("idle-bound");
        for i in 0..600 {
            fx.empty_session(&format!("s{i:03}"), 6 * MINUTE);
        }
        fx.state.lock().unwrap().sweeper =
            Some(Arc::new(Sweeper::new(Retentions::read(&fx.home), 0)));
        sweep_before_idle_exit(fx.state.clone()).await;
        assert_eq!(fx.sessions().len(), 600 - 256);
        // A sweep has completed: no second one.
        sweep_before_idle_exit(fx.state.clone()).await;
        assert_eq!(fx.sessions().len(), 600 - 256);
    }

    /// A home with `n` parked children whose files sit in a directory pi
    /// would keep them in, last written two hours ago.
    fn with_old_files(tag: &str, n: usize) -> Fixture {
        with_records(tag, |home| {
            let dir = home.join("pi/sessions/--w--");
            std::fs::create_dir_all(&dir).unwrap();
            for i in 0..n {
                let id = format!("ch_{i:08x}");
                let file = dir.join(format!("2026-01-01_{id}.jsonl"));
                std::fs::write(&file, "x").unwrap();
                set_age(&file, 2 * HOUR);
                record(home, &id, "p", HOUR);
                let path = home.join("agents").join(format!("{id}.json"));
                let mut v: serde_json::Value =
                    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                v["session_file"] = file.to_string_lossy().into_owned().into();
                std::fs::write(&path, v.to_string()).unwrap();
            }
        })
    }

    fn archived(fx: &Fixture) -> usize {
        std::fs::read_dir(fx.home.join("agents/sessions")).map_or(0, |d| d.count())
    }

    #[test]
    fn no_file_is_moved_while_removals_are_held() {
        let fx = with_old_files("move-held", 1);
        for hold in [
            |st: &mut DaemonState, on| st.hold_idle = on,
            |st: &mut DaemonState, on| st.upgrading = on,
            |st: &mut DaemonState, on| st.shutdown = on,
        ] {
            hold(&mut fx.state.lock().unwrap(), true);
            run_session_migration(&fx.state, MIGRATION_BATCH);
            assert_eq!(archived(&fx), 0);
            hold(&mut fx.state.lock().unwrap(), false);
        }
        run_session_migration(&fx.state, MIGRATION_BATCH);
        assert_eq!(archived(&fx), 1);
    }

    #[tokio::test]
    async fn the_sweep_before_an_idle_exit_moves_at_most_64_files() {
        let fx = with_old_files("idle-moves", 100);
        fx.state.lock().unwrap().sweeper =
            Some(Arc::new(Sweeper::new(Retentions::read(&fx.home), 0)));
        sweep_before_idle_exit(fx.state.clone()).await;
        assert_eq!(archived(&fx), 64);
    }

    /// `n` expired conversations in the archive.
    fn archived_old(fx: &Fixture, n: usize) {
        let dir = fx.home.join("agents/sessions");
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..n {
            let file = dir.join(format!("2026-01-01_ch_{i:08x}.jsonl"));
            std::fs::write(&file, "x").unwrap();
            set_age(&file, 61 * 24 * HOUR);
        }
    }

    const ARCHIVE_KEEP: u64 = crate::gc::DEFAULT_SUBAGENT_SESSION_RETENTION_MS;

    #[test]
    fn no_conversation_is_removed_while_removals_are_held() {
        let fx = Fixture::new("archive-held");
        archived_old(&fx, 1);
        for hold in [
            |st: &mut DaemonState, on| st.hold_idle = on,
            |st: &mut DaemonState, on| st.upgrading = on,
            |st: &mut DaemonState, on| st.shutdown = on,
        ] {
            hold(&mut fx.state.lock().unwrap(), true);
            run_archive_gc(&fx.state, ARCHIVE_KEEP, usize::MAX);
            assert_eq!(archived(&fx), 1);
            hold(&mut fx.state.lock().unwrap(), false);
        }
        run_archive_gc(&fx.state, ARCHIVE_KEEP, usize::MAX);
        assert_eq!(archived(&fx), 0);
    }

    /// S5: a file older than the retention when it is moved is not removed by
    /// the cleanup that follows.
    #[test]
    fn a_file_just_moved_outlives_the_cleanup_after_it() {
        let fx = with_old_files("move-then-clean", 1);
        set_age(
            &fx.home
                .join("pi/sessions/--w--/2026-01-01_ch_00000000.jsonl"),
            90 * 24 * HOUR,
        );
        run_session_migration(&fx.state, MIGRATION_BATCH);
        // With no record left to keep it.
        run_record_gc(&fx.state, Some(0));
        assert!(fx.records().is_empty());
        run_archive_gc(&fx.state, ARCHIVE_KEEP, usize::MAX);
        assert_eq!(archived(&fx), 1);
    }

    #[tokio::test]
    async fn the_sweep_before_an_idle_exit_looks_at_no_more_than_256_conversations() {
        let fx = Fixture::new("idle-archive");
        archived_old(&fx, 300);
        fx.state.lock().unwrap().sweeper =
            Some(Arc::new(Sweeper::new(Retentions::read(&fx.home), 0)));
        sweep_before_idle_exit(fx.state.clone()).await;
        assert_eq!(archived(&fx), 300 - 256);
    }

    #[tokio::test]
    async fn parking_a_child_holds_the_cap_at_once() {
        let fx = with_records("park-cap", |home| {
            for i in 0..64u64 {
                record(home, &format!("ch_{i:03}"), "p", HOUR + i * 1_000);
            }
        });
        start_agent_loops(&fx.state);
        {
            let st = fx.state.lock().unwrap();
            st.hosted.insert_warm_for_test("ch_new", "p");
            st.hosted.park("ch_new", "request").unwrap();
        }
        let oldest = fx.home.join("agents/ch_063.json");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while oldest.exists() {
            assert!(tokio::time::Instant::now() < deadline, "cap not applied");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let records = fx.records();
        assert_eq!(records.len(), 64);
        assert!(records.contains(&"ch_new".to_string()));
        fx.state.lock().unwrap().shutdown = true;
    }

    #[test]
    fn nothing_of_a_task_is_removed_while_removals_are_held() {
        let fx = Fixture::new("task-held");
        fx.task("s", "sh_1", 25 * HOUR);
        for hold in [
            |st: &mut DaemonState, on| st.hold_idle = on,
            |st: &mut DaemonState, on| st.upgrading = on,
            |st: &mut DaemonState, on| st.shutdown = on,
        ] {
            hold(&mut fx.state.lock().unwrap(), true);
            run_task_gc(&fx.state, 24 * HOUR);
            assert_eq!(fx.task_files("s"), 3);
            assert!(fx.has_task("sh_1"));
            hold(&mut fx.state.lock().unwrap(), false);
        }
        run_task_gc(&fx.state, 24 * HOUR);
        assert_eq!(fx.task_files("s"), 0);
    }

    /// What the sweeps of [`everything_removable`] would take.
    impl Fixture {
        /// Sessions, records, prompts, the task's files and the trash left.
        fn left(&self) -> (Vec<String>, Vec<String>, Vec<String>, usize, usize) {
            let trash =
                std::fs::read_dir(crate::gc::trash_dir(&self.home)).map_or(0, |d| d.count());
            (
                self.sessions(),
                self.records(),
                self.prompts(),
                self.task_files("s"),
                trash,
            )
        }

        /// Every sweep there is.
        fn sweep_all(&self) {
            self.sweep();
            run_task_gc(&self.state, 24 * HOUR);
            run_record_gc(&self.state, Some(24 * HOUR));
            crate::gc::empty_trash(&self.home, || pass(&self.state));
        }
    }

    /// One of each thing a sweep removes or moves, on a manual clock.
    fn everything_removable(tag: &str) -> Fixture {
        let fx = with_records(tag, |home| {
            record(home, "ch_old", "p", 25 * HOUR);
            prompt(home, "ch_orphan", HOUR);
        });
        fx.state.lock().unwrap().clock = crate::clock::Clock::manual_for_test();
        fx.session("gone", 25 * HOUR);
        fx.task("s", "sh_old", 25 * HOUR);
        std::fs::create_dir_all(crate::gc::trash_dir(&fx.home).join("left-over")).unwrap();
        fx
    }

    /// Sessions and tasks chosen before `close` shuts the gate are not removed
    /// after it, and no sweep removes or moves anything.
    async fn nothing_goes_after(fx: &Fixture, close: impl std::future::Future<Output = ()>) {
        let before = fx.left();
        let (found, since) = fx.scan();
        assert!(!found.is_empty());
        let (home, expired) = {
            let st = fx.state.lock().unwrap();
            let tasks = st.registry.tasks.values();
            let expired = expired_finished_tasks(tasks, now_ms(), 24 * HOUR);
            (st.home.clone(), expired)
        };
        assert_eq!(expired.len(), 1);

        close.await;

        assert!(fx.commit(&found, since).is_empty());
        remove_tasks(&fx.state, &home, expired);
        fx.sweep_all();
        assert_eq!(fx.left(), before);
    }

    /// The grace ends 30 s on, and everything goes.
    async fn goes_after_the_grace(fx: &Fixture) {
        end_grace(fx).await;
        everything_goes(fx);
    }

    async fn end_grace(fx: &Fixture) {
        let clock = fx.state.lock().unwrap().clock.clone();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while fx.state.lock().unwrap().hold_idle {
            assert!(
                std::time::Instant::now() < deadline,
                "the grace never ended"
            );
            clock.manual().unwrap().advance(30_000);
            tokio::task::yield_now().await;
        }
    }

    fn everything_goes(fx: &Fixture) {
        fx.sweep_all();
        let none = Vec::<String>::new();
        assert_eq!(fx.left(), (vec!["s".into()], none.clone(), none, 0, 0));
    }

    #[tokio::test]
    async fn nothing_is_removed_while_requests_are_paused() {
        let fx = everything_removable("gate-paused");
        nothing_goes_after(&fx, crate::handover::pause(&fx.state)).await;
        fx.state.lock().unwrap().upgrading = false;
        everything_goes(&fx);
    }

    /// `hold_for_reconnect` is what an upgraded daemon starts with.
    #[tokio::test]
    async fn nothing_is_removed_in_the_grace_after_an_upgrade() {
        let fx = everything_removable("gate-upgraded");
        nothing_goes_after(&fx, async { super::super::hold_for_reconnect(&fx.state) }).await;
        goes_after_the_grace(&fx).await;
    }

    #[tokio::test]
    async fn nothing_is_removed_in_the_grace_after_an_upgrade_that_closed_connections() {
        let fx = everything_removable("gate-failed");
        nothing_goes_after(&fx, fail_after_disconnecting(&fx)).await;
        goes_after_the_grace(&fx).await;
    }

    /// An upgrade whose handover file cannot be written: it fails after it has
    /// closed the connections.
    async fn fail_after_disconnecting(fx: &Fixture) {
        std::fs::create_dir_all(crate::handover::file_path(&fx.home)).unwrap();
        let file = std::fs::File::create(fx.home.join("fd")).unwrap();
        let fd = std::os::fd::AsRawFd::as_raw_fd(&file);
        let ready = crate::handover::Ready {
            exe: fx.home.join("next"),
            to_version: "next".into(),
            trigger: "test".into(),
        };
        let error = crate::handover::perform(&fx.state, fd, fd, ready).await;
        assert!(error.starts_with("write "), "{error}");
        assert!(!fx.state.lock().unwrap().upgrading);
    }

    /// The first upgrade's timer does not end the grace of the second.
    #[tokio::test]
    async fn a_later_grace_outlasts_the_timer_of_an_earlier_one() {
        let fx = Fixture::new("gate-graces");
        let clock = crate::clock::Clock::manual_for_test();
        fx.state.lock().unwrap().clock = clock.clone();
        let manual = clock.manual().unwrap();
        // The graces under way, by their timers.
        let timers = |n: usize| async move {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            let graces = || {
                let pending = manual.status().pending;
                pending
                    .iter()
                    .filter(|t| t.label == "handover-grace")
                    .count()
            };
            while graces() != n {
                assert!(std::time::Instant::now() < deadline, "not {n} graces");
                tokio::task::yield_now().await;
            }
        };
        super::super::hold_for_reconnect(&fx.state);
        timers(1).await;
        manual.advance(10_000);
        super::super::hold_for_reconnect(&fx.state);
        timers(2).await;
        manual.advance(20_000);
        timers(1).await;
        tokio::task::yield_now().await;
        assert!(fx.state.lock().unwrap().hold_idle);
        manual.advance(10_000);
        timers(0).await;
        assert!(!fx.state.lock().unwrap().hold_idle);
    }

    #[tokio::test]
    async fn closing_the_gate_waits_for_the_step_under_way() {
        let fx = Fixture::new("gate-step");
        let step = pass(&fx.state).unwrap();
        let state = fx.state.clone();
        let closing = tokio::spawn(async move { crate::handover::pause(&state).await });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !fx.state.lock().unwrap().upgrading {
            assert!(std::time::Instant::now() < deadline, "never paused");
            tokio::task::yield_now().await;
        }
        assert!(pass(&fx.state).is_none(), "a later step is let through");
        assert!(!closing.is_finished(), "closed with a step under way");
        drop(step);
        closing.await.unwrap();
    }

    /// The step outlasts the time the quiesce has: the upgrade is given up,
    /// and after the grace for the reconnects sweeps run again.
    #[tokio::test]
    async fn an_upgrade_that_cannot_close_the_gate_leaves_the_daemon_serving() {
        let fx = Fixture::new("gate-timeout");
        fx.state.lock().unwrap().clock = crate::clock::Clock::manual_for_test();
        let _step = pass(&fx.state).unwrap();
        let ready = crate::handover::Ready {
            exe: fx.home.join("next"),
            to_version: "next".into(),
            trigger: "test".into(),
        };
        let file = std::fs::File::create(fx.home.join("fd")).unwrap();
        let fd = std::os::fd::AsRawFd::as_raw_fd(&file);

        let error = crate::handover::perform(&fx.state, fd, fd, ready).await;

        assert!(error.starts_with("quiesce timed out"), "{error}");
        assert!(!fx.state.lock().unwrap().upgrading);
        assert!(pass(&fx.state).is_none());
        end_grace(&fx).await;
        assert!(pass(&fx.state).is_some());
    }

    /// The idle timer on its way out, held in its sweep.
    #[tokio::test]
    async fn activity_during_the_idle_sweep_leaves_a_later_idle_period_to_exit() {
        let fx = Fixture::new("idle-activity");
        let clock = crate::clock::Clock::manual_for_test();
        let sweeper = Arc::new(Sweeper::new(Retentions::read(&fx.home), 0));
        {
            let mut st = fx.state.lock().unwrap();
            st.clock = clock.clone();
            st.sweeper = Some(sweeper.clone());
        }
        let step_until = |what: &'static str, ready: fn(&DaemonState) -> bool| {
            let (state, clock) = (fx.state.clone(), clock.clone());
            async move {
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while !ready(&state.lock().unwrap()) {
                    assert!(std::time::Instant::now() < deadline, "timed out: {what}");
                    clock.manual().unwrap().advance(5_000);
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
        };
        let held = sweeper.idle.lock().await;
        maybe_arm_idle_timer(&fx.state);
        // The sweep holds the sweeper once it is waiting for this lock.
        step_until("the sweep", |st| {
            st.sweeper
                .as_ref()
                .is_some_and(|s| Arc::strong_count(s) > 2)
        })
        .await;
        fx.state
            .lock()
            .unwrap()
            .hosted
            .insert_warm_for_test("ch_new", "p");
        drop(held);
        step_until("the end of the timer", |st| st.idle_timer.is_none()).await;
        assert!(!fx.state.lock().unwrap().shutdown);

        fx.state
            .lock()
            .unwrap()
            .hosted
            .park("ch_new", "request")
            .unwrap();
        maybe_arm_idle_timer(&fx.state);
        step_until("the idle exit", |st| st.shutdown).await;
    }

    /// What is expired is made only after the sweep of a start, so that only
    /// the periodic one can remove it. The claim is looked at on a tick with
    /// nothing in the archive to remove: a removal there drops such a claim too.
    #[tokio::test]
    async fn the_periodic_tick_runs_every_cleanup() {
        let fx = Fixture::new("tick");
        let clock = crate::clock::Clock::manual_for_test();
        fx.state.lock().unwrap().clock = clock.clone();
        let manual = clock.manual().unwrap();
        // One with time left: a timer that has fired is listed until its
        // sleeper has run.
        let waiting_for_a_tick = || async {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            let armed = || {
                let pending = manual.status().pending;
                pending.iter().any(|t| t.label == "gc" && t.due_in_ms > 0)
            };
            while !armed() {
                assert!(std::time::Instant::now() < deadline, "no tick armed");
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        spawn_sweeps(&fx.state);
        waiting_for_a_tick().await;

        let archive = fx.home.join("agents/sessions");
        std::fs::create_dir_all(&archive).unwrap();
        let fresh = "2026-01-01_ch_eeeeeeee.jsonl";
        std::fs::write(archive.join(fresh), "x").unwrap();
        record(&fx.home, "ch_00000001", "p", 25 * HOUR);
        record(&fx.home, "ch_00000002", "p", HOUR);
        // Claims are kept as resolved paths; the temporary directory may be reached through a link.
        let home = std::fs::canonicalize(&fx.home).unwrap();
        let here = home.join("here.jsonl");
        std::fs::write(&here, "x").unwrap();
        let claims = serde_json::to_vec(&[home.join("gone.jsonl"), here.clone()]).unwrap();
        std::fs::write(fx.home.join("claimed-sessions.json"), claims).unwrap();
        // The records and claims as the daemon holds them.
        let (notices, _rx) = tokio::sync::mpsc::unbounded_channel();
        fx.state.lock().unwrap().hosted = crate::hosted::Hosted::new(fx.home.clone(), notices);

        manual.advance(crate::gc::FIRST_SWEEP_MAX_MS);
        waiting_for_a_tick().await;

        assert_eq!(fx.records(), ["ch_00000002"]);
        let claimed = std::fs::read(fx.home.join("claimed-sessions.json")).unwrap();
        let claimed: Vec<PathBuf> = serde_json::from_slice(&claimed).unwrap();
        assert_eq!(claimed, [here]);

        std::fs::write(archive.join(EXPIRED), "x").unwrap();
        set_age(&archive.join(EXPIRED), 61 * 24 * HOUR);
        manual.advance(crate::gc::interval_ms(24 * HOUR));
        waiting_for_a_tick().await;

        assert_eq!(names(&archive), [fresh]);
    }

    const OLD: &str = "2026-01-01_ch_00000000.jsonl";
    const EXPIRED: &str = "2026-01-01_ch_ffffffff.jsonl";

    /// One conversation to move, one expired in the archive and a claim on a
    /// file that is gone, on a manual clock.
    fn conversations(tag: &str) -> Fixture {
        let fx = with_old_files(tag, 1);
        fx.state.lock().unwrap().clock = crate::clock::Clock::manual_for_test();
        let archive = fx.home.join("agents/sessions");
        std::fs::create_dir_all(&archive).unwrap();
        std::fs::write(archive.join(EXPIRED), "x").unwrap();
        set_age(&archive.join(EXPIRED), 61 * 24 * HOUR);
        let claims = serde_json::to_vec(&[fx.home.join("gone.jsonl")]).unwrap();
        std::fs::write(fx.home.join("claimed-sessions.json"), claims).unwrap();
        fx
    }

    #[derive(Debug, PartialEq)]
    struct Conversations {
        /// Where the migration takes from.
        old: Vec<String>,
        archive: Vec<String>,
        claims: Vec<PathBuf>,
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn conversations_left(fx: &Fixture) -> Conversations {
        let claims = std::fs::read(fx.home.join("claimed-sessions.json")).unwrap();
        Conversations {
            old: names(&fx.home.join("pi/sessions/--w--")),
            archive: names(&fx.home.join("agents/sessions")),
            claims: serde_json::from_slice(&claims).unwrap(),
        }
    }

    /// A migration pass that calls `before` with the number of each hold it is
    /// about to ask for, the first from 1.
    fn migrate(
        state: &Shared,
        rename: session_migration::Rename,
        mut before: impl FnMut(usize),
    ) -> session_migration::Pass {
        let home = state.lock().unwrap().home.clone();
        let mut holds = 0;
        session_migration::pass(&home, MIGRATION_BATCH, rename, &mut |step| {
            holds += 1;
            before(holds);
            migration_hold(state, step)
        })
    }

    fn renamed(from: &Path, to: &Path) -> std::io::Result<()> {
        std::fs::rename(from, to)
    }

    /// The migration and the cleanup look before `close` shuts the gate, and
    /// neither they nor the pruning of claims removes or moves anything after.
    async fn conversations_stay_after(fx: &Fixture, close: impl std::future::Future<Output = ()>) {
        let before = conversations_left(fx);
        let expired = crate::gc::scan_archive(&fx.home, ARCHIVE_KEEP);
        assert_eq!(expired.len(), 1);
        let (scanned, at_scan) = std::sync::mpsc::channel();
        let (closed, at_close) = std::sync::mpsc::channel();
        let state = fx.state.clone();
        let migration = std::thread::spawn(move || {
            migrate(&state, renamed, |hold| {
                // Its second hold is the first after the scan.
                if hold == 2 {
                    scanned.send(()).unwrap();
                    at_close.recv().unwrap();
                }
            })
        });
        at_scan.recv_timeout(Duration::from_secs(10)).unwrap();

        close.await;

        closed.send(()).unwrap();
        let moved = migration.join().unwrap().moved;
        assert!(moved.is_empty(), "moved after its scan: {moved:?}");
        remove_conversations(&fx.state, &fx.home, &expired, ARCHIVE_KEEP);
        assert_eq!(conversations_left(fx), before, "removed after its scan");
        prune_claims(&fx.state.lock().unwrap());
        assert_eq!(conversations_left(fx), before, "claims pruned");
        run_session_migration(&fx.state, MIGRATION_BATCH);
        assert_eq!(conversations_left(fx), before, "migration");
        run_archive_gc(&fx.state, ARCHIVE_KEEP, usize::MAX);
        assert_eq!(conversations_left(fx), before, "archive cleanup");
    }

    fn conversations_go(fx: &Fixture) {
        prune_claims(&fx.state.lock().unwrap());
        assert!(conversations_left(fx).claims.is_empty());
        run_session_migration(&fx.state, MIGRATION_BATCH);
        run_archive_gc(&fx.state, ARCHIVE_KEEP, usize::MAX);
        let left = conversations_left(fx);
        assert_eq!((left.old, left.archive), (vec![], vec![OLD.to_string()]));
    }

    #[tokio::test]
    async fn no_conversation_is_touched_while_requests_are_paused() {
        let fx = conversations("files-paused");
        conversations_stay_after(&fx, crate::handover::pause(&fx.state)).await;
        fx.state.lock().unwrap().upgrading = false;
        conversations_go(&fx);
    }

    #[tokio::test]
    async fn no_conversation_is_touched_in_the_grace_after_an_upgrade() {
        let fx = conversations("files-upgraded");
        conversations_stay_after(&fx, async { super::super::hold_for_reconnect(&fx.state) }).await;
        end_grace(&fx).await;
        conversations_go(&fx);
    }

    #[tokio::test]
    async fn no_conversation_is_touched_in_the_grace_after_a_failed_upgrade() {
        let fx = conversations("files-failed");
        conversations_stay_after(&fx, fail_after_disconnecting(&fx)).await;
        end_grace(&fx).await;
        conversations_go(&fx);
    }

    /// With nothing left to move the pass forgets where to look, which is a
    /// removal too.
    #[test]
    fn a_gate_closed_after_the_scan_keeps_the_migrations_state() {
        let fx = with_old_files("move-state", 1);
        std::fs::remove_file(fx.home.join("pi/sessions/--w--").join(OLD)).unwrap();

        migrate(&fx.state, renamed, |hold| {
            fx.state.lock().unwrap().upgrading = hold > 1;
        });

        assert!(session_migration::pending(&fx.home));
        fx.state.lock().unwrap().upgrading = false;
        run_session_migration(&fx.state, MIGRATION_BATCH);
        assert!(!session_migration::pending(&fx.home));
    }

    /// Across filesystems the copy is made off the lock, and the gate may close
    /// meanwhile. Its holds: the records, the rename, the removal of a copy
    /// left behind, putting the copy in place, removing what is left of it.
    #[test]
    fn a_gate_closed_around_a_copy_keeps_the_copy_and_the_source() {
        let across = |_: &Path, _: &Path| Err(std::io::ErrorKind::CrossesDevices.into());
        for (closes_at, copy) in [(3, "left behind"), (4, "x")] {
            let fx = with_old_files(&format!("copy-{closes_at}"), 1);
            let archive = fx.home.join("agents/sessions");
            std::fs::create_dir_all(&archive).unwrap();
            let temp = archive.join(format!(".{OLD}.copy"));
            std::fs::write(&temp, "left behind").unwrap();

            let done = migrate(&fx.state, across, |hold| {
                fx.state.lock().unwrap().upgrading = hold >= closes_at;
            });

            assert!(done.moved.is_empty(), "{done:?}");
            assert_eq!(names(&archive), [format!(".{OLD}.copy")]);
            assert_eq!(std::fs::read_to_string(&temp).unwrap(), copy);
            assert!(fx.home.join("pi/sessions/--w--").join(OLD).exists());
        }
    }
}
