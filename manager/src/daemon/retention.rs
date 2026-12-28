//! What the daemon reclaims, and the one question asked before it removes or
//! moves anything.

use super::*;

/// Whether a sweep may remove or move anything now. Every removal and move
/// asks here: not while an in-place upgrade is quiescing or in the grace after
/// one, and not once a shutdown is decided.
pub(super) fn removals_allowed(st: &DaemonState) -> bool {
    !(st.shutdown || st.upgrading || st.hold_idle)
}

/// Most tasks forgotten per hold of the state lock.
const TASK_FORGET_BATCH: usize = 256;

/// What the sweep needs of a task it retires; not the record, whose command
/// can be large.
struct ExpiredTask {
    task_id: String,
    session_id: String,
    output_path: String,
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
            output_path: r.output_path.clone(),
        })
        .collect()
}

/// Delete the files of the tasks past their retention or cap, in every
/// session, and forget them.
pub(super) fn run_task_gc(state: &Shared, retention_ms: u64) {
    let (home, candidates) = {
        let st = state.lock().unwrap();
        if !removals_allowed(&st) {
            return;
        }
        let expired = expired_finished_tasks(st.registry.tasks.values(), now_ms(), retention_ms);
        (st.home.clone(), expired)
    };
    if candidates.is_empty() {
        return;
    }
    // Files are deleted with the state lock released. A task is forgotten only
    // once its files are gone; a failed remove is retried on the next sweep.
    let removed: Vec<String> = candidates
        .into_iter()
        .filter(|r| {
            if !removals_allowed(&state.lock().unwrap()) {
                return false;
            }
            let output = PathBuf::from(&r.output_path);
            remove_file_if_present(&crate::task::stderr_path_for(&output))
                && remove_file_if_present(&output)
                && remove_file_if_present(&registry::task_json_path(
                    &home,
                    &r.session_id,
                    &r.task_id,
                ))
        })
        .map(|r| r.task_id)
        .collect();
    if removed.is_empty() {
        return;
    }
    for batch in removed.chunks(TASK_FORGET_BATCH) {
        let mut st = state.lock().unwrap();
        for id in batch {
            st.registry.tasks.remove(id);
        }
    }
    lifecycle::log_line(
        &home,
        &format!(
            "gc: removed {} finished task(s): {}",
            removed.len(),
            crate::gc::log_ids(&removed)
        ),
    );
}

/// Remove a file, treating "already gone" as success.
fn remove_file_if_present(path: &Path) -> bool {
    match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A daemon state over a home of its own, removed when dropped.
    struct Fixture {
        home: PathBuf,
        state: Shared,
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
            Fixture { home, state }
        }

        /// A finished task with its three files, ended `age_ms` ago.
        fn task(&self, sid: &str, task_id: &str, age_ms: u64) {
            let output = registry::task_output_path(&self.home, sid, task_id);
            std::fs::create_dir_all(output.parent().unwrap()).unwrap();
            let ended = now_ms() - age_ms;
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
}
