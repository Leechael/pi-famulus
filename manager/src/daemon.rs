//! Daemon core (design doc §3.1–§3.4): unix socket listener, accept loop,
//! hello handshake + connection registry, request dispatch, event fanout, and
//! the anti-zombie lifecycle — zero active connections for 5s -> graceful
//! shutdown (SIGTERM all task groups -> 2s -> SIGKILL -> clean socket/pid).

use crate::lifecycle::{self, Claim};
use crate::proto::*;
use crate::registry::{self, Access, Registry, TaskEntry};
use crate::task;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, Notify};

/// §3.2: zero active connections for this long -> graceful shutdown.
const IDLE_SHUTDOWN: Duration = Duration::from_secs(5);
/// The latest the first GC tick comes after a start: long enough for live
/// sessions to reconnect after a crash, however long the interval is.
const FIRST_SWEEP_MAX: Duration = Duration::from_secs(10);
/// What the sweep before an idle shutdown does at most, so that exit is not
/// held: session directories removed (those found but spared do not count), legacy session files migrated, and
/// expired session archives examined.
const IDLE_SWEEP_MAX_SESSIONS: usize = 256;
const IDLE_SWEEP_MAX_MIGRATIONS: usize = 64;
const IDLE_SWEEP_MAX_ARCHIVES: usize = 256;
/// §3.2/§3.3: SIGTERM grace before SIGKILL.
const KILL_GRACE: Duration = Duration::from_secs(2);
/// Hygiene: a connection must complete hello within this window (it does not
/// count as an active connection until then).
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// Server-side cap on raw bytes for one output read.
const MAX_OUTPUT_READ: u64 = 1024 * 1024;
/// Cap on a chunk's JSON-escaped size (control bytes escape to 6 bytes each),
/// leaving room for the response envelope inside the 4 MiB frame.
const CHUNK_JSON_BUDGET: usize = MAX_FRAME_SIZE as usize - 64 * 1024;
/// Poll interval for a process group that outlived its runner (fallback
/// only: normally the runner guards its group and its exit says "empty").
const GROUP_POLL: Duration = Duration::from_millis(500);
/// Best-effort live process-group CPU refresh interval.
const LIVE_CPU_POLL: Duration = Duration::from_secs(2);
/// How long a closing intercom port waits for its relay to write what its
/// worker already answered. It is what the bridge gives a session to take
/// one frame before it calls the write's outcome unknown
/// (`intercom-write-ack`), so a frame still being written is not cut short
/// of that either.
const INTERCOM_DRAIN: Duration = Duration::from_secs(5);

type OutTx = mpsc::Sender<OutFrame>;

/// One frame queued for a connection's writer. Output events say which
/// task and cursor they carry, so the writer can record how far the client
/// really got (`ConnHandle::written`). `ack` frames (the intercom port
/// relay) resolve only after the bytes hit the socket: delivered/read
/// receipt semantics depend on that ordering.
pub struct OutFrame {
    bytes: Arc<Vec<u8>>,
    output: Option<(String, u64)>,
    ack: Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
}

impl OutFrame {
    fn plain(bytes: Arc<Vec<u8>>) -> OutFrame {
        OutFrame {
            bytes,
            output: None,
            ack: None,
        }
    }
    fn output(bytes: Arc<Vec<u8>>, task_id: &str, next_cursor: u64) -> OutFrame {
        OutFrame {
            bytes,
            output: Some((task_id.to_string(), next_cursor)),
            ack: None,
        }
    }
    fn ack(bytes: Arc<Vec<u8>>, ack: tokio::sync::oneshot::Sender<Result<(), String>>) -> OutFrame {
        OutFrame {
            bytes,
            output: None,
            ack: Some(ack),
        }
    }
}

/// Per connection: the output cursor it has been written up to, per watched
/// task (set to where the watch started, then advanced by the writer).
type Written = Arc<Mutex<HashMap<String, u64>>>;
pub type Shared = Arc<Mutex<DaemonState>>;

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ConnRole {
    Parent,
    Cli,
    Child,
}

pub struct ConnHandle {
    pub kind: ClientKind,
    pub role: ConnRole,
    pub child_id: Option<String>,
    pub session_id: Option<String>,
    pub tx: OutTx,
    /// Fired to make the connection's read loop exit (session rebind).
    pub die: Arc<Notify>,
    pub written: Written,
    /// Its writer task, aborted when an upgrade cannot wait for it to flush.
    #[cfg_attr(windows, allow(dead_code))]
    pub writer: tokio::task::AbortHandle,
    /// Holds a supervision lease (`serve` / `top`) until it disconnects.
    pub supervisor: bool,
}

pub struct SessionEntry {
    pub pi_pid: u32,
    pub conn_id: Option<u64>,
    pub cwd: Option<String>,
    pub extension_version: Option<String>,
    pub protocol: Option<u32>,
    pub connected_at: u64,
    pub last_seen: u64,
    /// `DaemonState::activity_seq` at the latest connect or disconnect.
    pub activity: u64,
    /// Set by shutdown_session so a later socket close is not a crash.
    pub ended_clean: bool,
}

/// A shell start waiting behind the load scheduler (not yet spawned).
pub struct QueuedShell {
    pub task_id: String,
    pub session_id: String,
    pub conn_id: u64,
    pub kind: TaskKind,
    pub command: String,
    pub cwd: String,
    pub env: HashMap<String, String>,
    pub timeout_ms: Option<u64>,
    pub origin: Option<Origin>,
    pub key: Option<String>,
    pub label: Option<String>,
    pub shell: Option<ShellSpec>,
    pub script_lease: Option<String>,
    pub out_path: PathBuf,
    pub queued_at_ms: u64,
}

/// Asks the accept loop to make the messaging bridge match the current
/// leases (Supervised iff some connection holds one), or to hot-reload it.
struct SupervisionRequest {
    reload: bool,
    reply: Option<tokio::sync::oneshot::Sender<String>>,
}

pub struct DaemonState {
    pub home: PathBuf,
    pub started_at_ms: u64,
    pub registry: Registry,
    /// Active (hello-completed) connections; the §3.2 idle rule counts these.
    pub conns: HashMap<u64, ConnHandle>,
    pub sessions: HashMap<String, SessionEntry>,
    /// Set once session GC is running (`spawn_session_gc`).
    sweeper: Option<Arc<SessionSweeper>>,
    /// The latest [`SessionEntry::activity`] of any session evicted from
    /// `sessions`: session GC cannot tell which of those it no longer finds
    /// there was active since its scan began.
    evicted_activity: u64,
    /// What session GC has read, so that an unchanged session is not read
    /// again. Held for a whole scan, so never taken under this state's lock.
    gc_cache: Arc<Mutex<crate::gc::ScanCache>>,
    /// Counts session connects and disconnects, so that session GC can tell
    /// what happened after its scan began without comparing clock readings.
    pub activity_seq: u64,
    pub next_conn_id: u64,
    pub idle_timer: Option<tokio::task::JoinHandle<()>>,
    pub shutdown: bool,
    pub shutdown_notify: Arc<Notify>,
    /// Time source for the daemon's own timers (see `clock.rs`).
    pub clock: crate::clock::Clock,
    /// Turned true to park every task's pumps and exit watch between two
    /// reads, so their state sits in the entries (an in-place upgrade).
    pub park_tx: tokio::sync::watch::Sender<bool>,
    /// An in-place upgrade is quiescing: no idle shutdown, no new requests.
    pub upgrading: bool,
    /// Right after an in-place upgrade: every client is reconnecting, so the
    /// zero-connection idle shutdown must not fire yet.
    pub hold_idle: bool,
    /// Which grace is under way: a later one outlasts an earlier one's timer.
    hold_epoch: u64,
    #[cfg_attr(windows, allow(dead_code))]
    pub foreground: bool,
    /// Requests being served, and connection writers still flushing (an
    /// upgrade waits for both).
    pub inflight: Arc<std::sync::atomic::AtomicUsize>,
    pub writers: Arc<std::sync::atomic::AtomicUsize>,
    /// In-place upgrades this pid has gone through, and the latest attempt.
    pub generation: u32,
    pub last_upgrade: Option<UpgradeInfo>,
    /// Asks the accept loop to upgrade in place (the trigger is kept next
    /// to it).
    pub upgrade_notify: Arc<Notify>,
    /// Asked for and being preflighted, or preflighted and ready.
    pub upgrade_pending: bool,
    /// The accept loop has taken a ready upgrade: from here until it is over,
    /// no idle shutdown.
    pub upgrade_claimed: bool,
    pub upgrade_ready: Option<crate::handover::Ready>,
    /// Recent `start` request keys ("<session>\0<key>", task id), oldest
    /// first: a retried start returns the task it already started.
    pub start_keys: std::collections::VecDeque<(String, String)>,
    /// Revoked codemode script leases (session_id, lease_id) for atomic cancellation.
    pub revoked_leases: HashSet<(String, String)>,
    pub revoked_lease_order: std::collections::VecDeque<(String, String)>,
    /// Shells waiting for load to drop below maxLoad.
    pub load_queue: std::collections::VecDeque<QueuedShell>,
    /// Latest smoothed real host CPU busy cores from OS counters.
    pub host_cpu_cores: Option<f64>,
    /// Wakes the load-scheduler loop when a shell exits, CPU samples refresh,
    /// or load config changes.
    pub load_notify: Arc<Notify>,
    /// Runs on both sides of the rename of a session removal, `true` after
    /// it, with the session's path: what another process does then.
    #[cfg(test)]
    gc_commit_hook: Option<GcCommitHook>,
    /// Hosted `pi --mode rpc` subagents.
    pub hosted: crate::hosted::Hosted,
    agent_notices: Option<mpsc::UnboundedReceiver<crate::hosted::Notice>>,
    supervision: mpsc::UnboundedSender<SupervisionRequest>,
    supervision_rx: Option<mpsc::UnboundedReceiver<SupervisionRequest>>,
    /// The messaging bridge runtime currently served over `intercom`
    /// requests; `None` while the bridge is down (and why, in
    /// `intercom_error`). Swapped by the accept loop on every bridge
    /// (re)start; brief locked access only (clone the Arc).
    pub intercom_rt: Arc<Mutex<Option<crate::intercom::Shared>>>,
    /// Why the bridge is down, when `intercom_rt` is `None`.
    pub intercom_error: Arc<Mutex<Option<String>>>,
    /// One intercom op queue per manager connection that sent an
    /// `intercom` request (protocol 7). The map lock is held only for
    /// get/insert/remove, never across an op: a worker task per connection
    /// owns the port and serializes its ops in wire order.
    pub(crate) intercom_ports: Arc<Mutex<HashMap<u64, IntercomEntry>>>,
}

/// One connection's intercom op queue. A worker task owns the port and
/// serves the queue in wire order; close and reset only signal it, so a
/// slow op never delays teardown or the accept loop.
pub(crate) struct IntercomEntry {
    tx: mpsc::Sender<IntercomOp>,
    shutdown: tokio::sync::watch::Sender<bool>,
    /// Bumped by reset_intercom_ports: the worker drops its port, answers
    /// queued ops with E_INTERCOM_RESET, then publishes intercom_reset as the
    /// completion fence. Keeping the worker preserves wire order.
    reset: tokio::sync::watch::Sender<u64>,
}

/// One queued intercom op: the client-protocol request plus the request id
/// to answer with.
struct IntercomOp {
    id: String,
    req: serde_json::Value,
}

#[cfg(test)]
type GcCommitHook = Arc<dyn Fn(bool, &std::path::Path) + Send + Sync>;

/// Bound on remembered start keys.
const START_KEYS_MAX: usize = 512;
/// Bound on remembered revoked script leases.
const REVOKED_LEASES_MAX: usize = 2048;
/// Bound on disconnected sessions without live work retained in daemon RAM.
/// Connected sessions and sessions owning running/lingering tasks or warm
/// hosted agents are never evicted by this cap.
pub(crate) const DISCONNECTED_SESSIONS_MEM_MAX: usize = 512;
/// Hard byte budget for `StatusOk.sessions` JSON so `StatusOk` never approaches `MAX_FRAME_SIZE`.
const STATUS_SESSIONS_BUDGET: usize = 2 * 1024 * 1024;
/// Bound on queued shells waiting behind the load scheduler.
const LOAD_QUEUE_MAX: usize = 1024;
const LOAD_TICK: Duration = Duration::from_millis(500);

impl DaemonState {
    fn new(home: PathBuf, registry: Registry, foreground: bool) -> DaemonState {
        let (notice_tx, notice_rx) = mpsc::unbounded_channel();
        let (supervision, supervision_rx) = mpsc::unbounded_channel();
        let hosted_home = home.clone();
        DaemonState {
            home,
            started_at_ms: now_ms(),
            registry,
            conns: HashMap::new(),
            sessions: HashMap::new(),
            sweeper: None,
            evicted_activity: 0,
            gc_cache: Arc::default(),
            #[cfg(test)]
            gc_commit_hook: None,
            activity_seq: 0,
            next_conn_id: 1,
            idle_timer: None,
            shutdown: false,
            shutdown_notify: Arc::new(Notify::new()),
            clock: crate::clock::Clock::from_env(),
            park_tx: tokio::sync::watch::channel(false).0,
            upgrading: false,
            hold_idle: false,
            hold_epoch: 0,
            foreground,
            inflight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            writers: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            generation: 0,
            last_upgrade: None,
            upgrade_notify: Arc::new(Notify::new()),
            upgrade_pending: false,
            upgrade_claimed: false,
            upgrade_ready: None,
            start_keys: std::collections::VecDeque::new(),
            revoked_leases: HashSet::new(),
            revoked_lease_order: std::collections::VecDeque::new(),
            load_queue: std::collections::VecDeque::new(),
            host_cpu_cores: None,
            load_notify: Arc::new(Notify::new()),
            hosted: crate::hosted::Hosted::new(hosted_home, notice_tx),
            agent_notices: Some(notice_rx),
            supervision,
            supervision_rx: Some(supervision_rx),
            intercom_rt: Arc::new(Mutex::new(None)),
            intercom_error: Arc::new(Mutex::new(None)),
            intercom_ports: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

pub async fn run(home: PathBuf, foreground: bool, handover: Option<PathBuf>) -> i32 {
    if let Some(path) = handover {
        #[cfg(unix)]
        {
            return run_restored(home, path).await;
        }
        #[cfg(windows)]
        {
            let _ = path;
            eprintln!("pi-famulus: in-place upgrade is not supported on Windows");
            return 1;
        }
    }
    if let Err(e) = std::fs::create_dir_all(&home) {
        eprintln!("pi-famulus: cannot create {}: {e}", home.display());
        return 1;
    }
    // §3.1: the lifetime lock on manager.lock decides who the daemon is; the
    // holder removes stale socket/pid files before binding. Held until exit.
    let daemon_lock = match lifecycle::claim_daemon(&home) {
        Ok(Claim::Acquired(guard)) => guard,
        Ok(Claim::AlreadyRunning { pid }) => {
            match pid {
                Some(pid) => println!("pi-famulus already running (pid {pid})"),
                None => println!("pi-famulus already running (starting up)"),
            }
            return 0;
        }
        Err(e) => {
            eprintln!("pi-famulus: daemon lock failed: {e}");
            return 1;
        }
    };

    // The pid file and the socket before the scan: a large home takes
    // seconds to load, longer than a spawning client waits for the socket.
    // A client that connects meanwhile queues in the listen backlog and is
    // accepted once `serve` runs. The pid file first: whoever can connect
    // may read it at once (identity is the lock, the pid file is
    // informational).
    if let Err(e) = lifecycle::write_pid_file(&home, std::process::id()) {
        eprintln!("pi-famulus: cannot write pid file: {e}");
        return 1;
    }
    // Bind the well-known socket / named pipe (§3.1).
    let sock = lifecycle::socket_path(&home);
    let listener = match crate::ipc::bind(&home).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("pi-famulus: cannot listen on {}: {e}", sock.display());
            return 1;
        }
    };
    // Committed to serving: everything the spawner reads from our pipes (the
    // contention line, startup failures) is out. Later output goes to
    // manager.log, which survives the spawner.
    if !foreground {
        lifecycle::redirect_stdio_to_log(&home);
    }

    let mut registry = Registry::new(home.clone());
    // Test hook: stand in for a scan over a large home (thousands of records).
    if cfg!(debug_assertions) {
        if let Some(ms) = std::env::var("PI_FAMULUS_TEST_SLOW_SCAN_MS")
            .ok()
            .and_then(|v| v.parse().ok())
        {
            std::thread::sleep(Duration::from_millis(ms));
        }
    }
    let scan = lifecycle::scan_tasks(&home, &mut registry);
    let state: Shared = Arc::new(Mutex::new(DaemonState::new(
        home.clone(),
        registry,
        foreground,
    )));

    lifecycle::log_line(
        &home,
        &format!(
            "daemon started pid={} version={} orphaned={} loaded={}",
            std::process::id(),
            crate::VERSION,
            scan.orphaned,
            scan.loaded
        ),
    );
    crate::events::emit(
        &home,
        None,
        "daemon.start",
        None,
        serde_json::json!({
            "pid": std::process::id(),
            "version": crate::VERSION,
            "protocol": PROTOCOL,
            "orphaned": scan.orphaned,
            "loaded": scan.loaded,
        }),
    );
    if foreground {
        eprintln!(
            "pi-famulus {} listening on {} (pid {})",
            crate::VERSION,
            sock.display(),
            std::process::id()
        );
    }
    start_agent_loops(&state);
    serve(state, listener, daemon_lock).await
}

/// Clients get this long to reconnect after an in-place upgrade before the
/// zero-connection idle rule (§3.2) applies again.
#[cfg_attr(windows, allow(dead_code))]
const HANDOVER_GRACE: Duration = Duration::from_secs(30);

/// The new image after an in-place upgrade (`daemon --handover <file>`).
#[cfg(unix)]
async fn run_restored(home: PathBuf, path: PathBuf) -> i32 {
    let restored = match crate::handover::restore(&path) {
        Ok(r) => r,
        Err(e) => {
            // No crash recovery (§3.2): exiting closes the lifeline and
            // every runner takes its group down.
            lifecycle::log_line(&home, &format!("upgrade: restore failed: {e}; exiting"));
            eprintln!("pi-famulus: upgrade restore failed: {e}");
            std::process::exit(1);
        }
    };
    // deferred: integration test of this redirect from a pre-fix image | impact: none known; an upgrade from an old binary would keep spawner pipes until the next restart | trigger: any report of EPIPE-style relay stalls after an upgrade
    // The previous image redirected already unless it ran in the foreground;
    // either way the restored image serves for good now.
    if !restored.snap.foreground {
        lifecycle::redirect_stdio_to_log(&home);
    }
    let live = crate::handover::live_ids(&restored);
    let crate::handover::Restored {
        snap,
        listener,
        lock,
        entries,
    } = restored;
    let mut registry = Registry::new(home.clone());
    lifecycle::scan_tasks_except(&home, &mut registry, &live);
    for e in entries {
        registry.tasks.insert(e.record.task_id.clone(), e);
    }
    crate::intercom::carry_dedup(snap.intercom_dedup.clone());
    let mut st = DaemonState::new(home.clone(), registry, snap.foreground);
    st.started_at_ms = snap.started_at_ms;
    st.generation = snap.generation;
    st.last_upgrade = Some(UpgradeInfo {
        at: now_ms(),
        ok: true,
        from_version: snap.from_version.clone(),
        to_version: Some(crate::VERSION.to_string()),
        error: None,
        trigger: snap.trigger.clone(),
    });
    // Refresh manager.pid so `version` reflects the upgraded binary.
    let _ = lifecycle::write_pid_file(&home, std::process::id());
    let mut restored_sessions: Vec<&_> = snap.sessions.iter().collect();
    restored_sessions.sort_by_key(|s| s.last_seen);
    for s in restored_sessions {
        st.sessions.insert(
            s.session_id.clone(),
            SessionEntry {
                pi_pid: s.pi_pid,
                conn_id: None,
                cwd: s.cwd.clone(),
                extension_version: s.extension_version.clone(),
                protocol: s.protocol,
                connected_at: s.connected_at,
                last_seen: s.last_seen,
                activity: 0,
                ended_clean: false,
            },
        );
    }
    // Immediately shed excess disconnected sessions carried from an older
    // daemon image so `status` and memory recover on handover without restart.
    prune_disconnected_sessions_locked(&mut st);
    for (sid, key) in snap.start_keys.iter().cloned() {
        st.start_keys.push_back((sid, key));
    }
    let _ = snap.agent_permits;
    let _ = snap.agent_permit_details;
    let _ = snap.agent_permit_flags;
    let clock = st.clock.clone();
    clock.resume_at(snap.clock_now_ms);
    let state: Shared = Arc::new(Mutex::new(st));
    // Clients reconnect within moments; the idle rule and GC wait for them.
    hold_for_reconnect(&state);
    for id in &live {
        crate::handover::restart_task(&state, id);
        crate::handover::rearm_timers(&state, id);
    }
    lifecycle::log_line(
        &home,
        &format!(
            "upgraded in place: {} -> {} (pid {}, generation {}, {} live task(s))",
            snap.from_version,
            crate::VERSION,
            std::process::id(),
            snap.generation,
            live.len()
        ),
    );
    start_agent_loops(&state);
    serve(state, listener, lock).await
}

/// Pis whose connections an upgrade closed, whether or not it got to exec,
/// have not said again what they have open: for [`HANDOVER_GRACE`] there is
/// no idle exit and nothing is removed or moved.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn hold_for_reconnect(state: &Shared) {
    let (clock, epoch) = {
        let mut st = state.lock().unwrap();
        st.hosted.gate().hold_for_reconnect(true);
        st.hold_idle = true;
        st.hold_epoch += 1;
        (st.clock.clone(), st.hold_epoch)
    };
    let state = state.clone();
    tokio::spawn(async move {
        clock.sleep("handover-grace", HANDOVER_GRACE).await;
        {
            let mut st = state.lock().unwrap();
            if st.hold_epoch != epoch {
                return;
            }
            st.hold_idle = false;
            st.hosted.gate().hold_for_reconnect(false);
        }
        drain_load_queue(&state);
        maybe_arm_idle_timer(&state);
    });
}

/// Handover keeps permits while sessions have a chance to reconnect. Once
/// that grace ends, sessions still disconnected cannot own live children.
#[cfg_attr(windows, allow(dead_code))]
/// Ctrl-C, or an injected stand-in. Pin the returned future once, outside
/// the accept loop. A registration error completes the inner future with
/// `Err`; polling that future again panics, so the `Err` is turned into a
/// pending wait here and that wait must survive later iterations.
#[cfg(any(windows, test))]
fn ctrl_c_or_pending(
    home: &std::path::Path,
    ctrl_c: impl std::future::Future<Output = std::io::Result<()>>,
) -> impl std::future::Future<Output = ()> {
    let home = home.to_path_buf();
    async move {
        match ctrl_c.await {
            Ok(()) => {}
            Err(e) => {
                lifecycle::log_line(&home, &format!("Ctrl-C listener error: {e}"));
                std::future::pending::<()>().await;
            }
        }
    }
}

/// Starts the messaging bridge; a failure leaves the manager (and its
/// tasks) running without messaging. A bridge that is off on purpose (the
/// harness switch, Windows) is not logged as a failure.
async fn start_bridge(
    home: &Path,
    clock: crate::clock::Clock,
) -> (Option<crate::intercom::Running>, Option<String>) {
    let started = match crate::intercom::bridge_config(home) {
        Ok(config) => crate::intercom::start(config, clock).await,
        Err(error) => Err(error),
    };
    match started {
        Ok(running) => (Some(running), None),
        Err(error) if crate::intercom::bridge_off_on_purpose(&error) => (None, Some(error)),
        Err(error) => {
            lifecycle::log_line(
                home,
                &format!("intercom: {error}; continuing without messaging"),
            );
            (None, Some(error))
        }
    }
}

/// The accept loop, shared by a fresh daemon and one restored after an
/// in-place upgrade. Also runs the upgrade itself when asked.
async fn serve(
    state: Shared,
    listener: crate::ipc::Listener,
    daemon_lock: lifecycle::DaemonLockGuard,
) -> i32 {
    let home = state.lock().unwrap().home.clone();

    let intercom_clock = state.lock().unwrap().clock.clone();
    // Restarted after a failed in-place upgrade, which only Unix performs.
    #[cfg_attr(windows, allow(unused_mut))]
    let (mut intercom, mut bridge_error) = start_bridge(&home, intercom_clock.clone()).await;
    publish_bridge(&state, &intercom, &bridge_error);

    // §3.2: forget gone sessions past their retention, now and periodically.
    spawn_session_gc(&state);
    spawn_load_scheduler(&state);
    let live_cpu_sampler = spawn_live_cpu_sampler(&state);
    // In-place upgrade when the binary on disk changes (Unix only).
    #[cfg(unix)]
    spawn_exe_watch(&state);
    #[cfg(feature = "test-clock")]
    spawn_test_owner_watch(&home);

    // §3.2: the idle rule applies from boot (clients connect within 2s of
    // spawn per §3.1, so this never fires for a healthy startup).
    maybe_arm_idle_timer(&state);

    let (shutdown_notify, upgrade_notify, mut supervision_rx) = {
        let mut st = state.lock().unwrap();
        (
            st.shutdown_notify.clone(),
            st.upgrade_notify.clone(),
            st.supervision_rx.take().expect("supervision receiver"),
        )
    };
    #[cfg(unix)]
    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    #[cfg(unix)]
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();
    #[cfg(windows)]
    let ctrl_c = ctrl_c_or_pending(&home, tokio::signal::ctrl_c());
    #[cfg(windows)]
    tokio::pin!(ctrl_c);

    // Keep accepting while shutting down: a new client then gets a prompt
    // "manager is shutting down" instead of hanging until its hello timeout
    // (and, under `test-clock`, can still step the manual clock).
    let mut shutdown_task: Option<tokio::task::JoinHandle<()>> = None;
    loop {
        tokio::select! {
            res = listener.accept() => match res {
                Ok(stream) => {
                    #[cfg(feature = "test-clock")]
                    ACCEPTED_CONNECTIONS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let s = state.clone();
                    tokio::spawn(async move { handle_conn(s, stream).await });
                }
                Err(e) => {
                    lifecycle::log_line(&home, &format!("accept error: {e}"));
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            },
            Some(request) = supervision_rx.recv(), if shutdown_task.is_none() => {
                // A home that waits for another home's bridge tries again here.
                let waiting = intercom.is_none()
                    && bridge_error.as_deref() == Some(crate::intercom::BRIDGE_ELSEWHERE);
                if request.reload || waiting {
                    if let Some(current) = intercom.take() {
                        crate::intercom::carry_dedup(current.shutdown_for_handover().await);
                    }
                    (intercom, bridge_error) = start_bridge(&home, intercom_clock.clone()).await;
                }
                let status = apply_supervision(&state, &mut intercom, &mut bridge_error).await;
                bridge_changed(&state, &intercom, &bridge_error).await;
                if let Some(reply) = request.reply {
                    let _ = reply.send(status);
                }
            },
            _ = upgrade_notify.notified(), if shutdown_task.is_none() => {
                #[cfg(unix)]
                {
                    // Claimed before the first await: from here on an idle
                    // timer cannot shut down.
                    if let Some(ready) = crate::handover::claim(&state) {
                        if let Some(runtime) = intercom.take() {
                            crate::intercom::carry_dedup(runtime.shutdown_for_handover().await);
                        }
                        // Returns only if the upgrade did not happen.
                        let performing = crate::handover::perform(&state, listener.as_raw_fd(), daemon_lock.raw_fd(), ready);
                        let signalled = async {
                            tokio::select! {
                                _ = async {
                                    match sigterm.as_mut() {
                                        Some(s) => { s.recv().await; }
                                        None => std::future::pending::<()>().await,
                                    }
                                } => {}
                                _ = async {
                                    match sigint.as_mut() {
                                        Some(s) => { s.recv().await; }
                                        None => std::future::pending::<()>().await,
                                    }
                                } => {}
                            }
                        };
                        let _ = crate::handover::unless_signalled(&state, signalled, performing).await;
                        if intercom.is_none() && !state.lock().unwrap().shutdown {
                            (intercom, bridge_error) = start_bridge(&home, intercom_clock.clone()).await;
                            apply_supervision(&state, &mut intercom, &mut bridge_error).await;
                            bridge_changed(&state, &intercom, &bridge_error).await;
                        }
                    }
                }
                #[cfg(windows)]
                {
                    let _ = &upgrade_notify;
                    // Take the ready value out of the lock before fail_unsupported
                    // re-locks the same non-reentrant Mutex (edition 2021 temporary scope
                    // would otherwise hold the guard across that call).
                    let ready = state.lock().unwrap().upgrade_ready.take();
                    if let Some(ready) = ready {
                        let _ = crate::handover::fail_unsupported(&state, ready);
                    }
                }
            }
            _ = shutdown_notify.notified(), if shutdown_task.is_none() => {
                shutdown_task = Some(begin_shutdown(&state, intercom.as_ref()));
            }
            _ = async {
                #[cfg(unix)]
                {
                    match sigterm.as_mut() {
                        Some(s) => { s.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                }
                #[cfg(windows)]
                {
                    // The adapter is pinned outside the loop. A fresh wrapper
                    // here would poll the already-completed signal future
                    // after a registration error and panic the daemon.
                    (&mut ctrl_c).await;
                }
            }, if shutdown_task.is_none() => {
                lifecycle::log_line(&home, if cfg!(windows) { "received Ctrl-C" } else { "received SIGTERM" });
                shutdown_task = Some(begin_shutdown(&state, intercom.as_ref()));
            }
            _ = async {
                #[cfg(unix)]
                {
                    match sigint.as_mut() {
                        Some(s) => { s.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                }
                #[cfg(windows)]
                {
                    std::future::pending::<()>().await
                }
            }, if shutdown_task.is_none() => {
                lifecycle::log_line(&home, "received SIGINT");
                shutdown_task = Some(begin_shutdown(&state, intercom.as_ref()));
            }
            _ = async {
                match shutdown_task.as_mut() {
                    Some(t) => { let _ = t.await; }
                    None => std::future::pending::<()>().await,
                }
            } => break,
        }
    }
    if let Some(intercom) = intercom {
        intercom.shutdown().await;
    }
    live_cpu_sampler.abort();
    drop(daemon_lock);
    0
}

fn spawn_live_cpu_sampler(state: &Shared) -> tokio::task::JoinHandle<()> {
    let state = state.clone();
    tokio::spawn(async move {
        let mut tracker = task::LiveCpuTracker::default();
        let mut host_cpu = crate::load::HostCpuTracker::default();
        // Prime the host CPU baseline immediately, then take an early sample
        // after 250ms so calibrated host CPU load is ready right after boot.
        let _ = host_cpu.update(crate::sys::host_cpu_ticks(), crate::load::ncpu());
        let mut first_tick = true;
        loop {
            let sleep_for = if first_tick {
                first_tick = false;
                Duration::from_millis(250)
            } else {
                LIVE_CPU_POLL
            };
            tokio::time::sleep(sleep_for).await;
            let host_cores = host_cpu.update(crate::sys::host_cpu_ticks(), crate::load::ncpu());
            let running: Vec<(String, u32)> = {
                let st = state.lock().unwrap();
                st.registry
                    .tasks
                    .values()
                    .filter(|entry| {
                        entry.record.status == TaskStatus::Running
                            && !entry.record.queued
                            && entry.record.pid != 0
                    })
                    .map(|entry| (entry.record.task_id.clone(), entry.record.pid))
                    .collect()
            };
            let active: HashSet<String> = running.iter().map(|(id, _)| id.clone()).collect();
            tracker.retain(&active);
            let at = std::time::Instant::now();
            let sampled_at = now_ms();
            let pgids: Vec<u32> = running.iter().map(|(_, pgid)| *pgid).collect();
            let samples = task::live_group_usage_many(&pgids);
            let readings: Vec<(String, Option<task::LiveCpuReading>, Option<u64>)> = running
                .into_iter()
                .map(|(id, pgid)| {
                    let usage = samples.get(&pgid).copied().flatten();
                    let reading = match usage {
                        Some(u) => Some(tracker.update(&id, at, u.user_ms, u.system_ms)),
                        None => {
                            tracker.mark_unavailable(&id);
                            None
                        }
                    };
                    (id, reading, usage.map(|u| u.rss_kb))
                })
                .collect();
            let mut st = state.lock().unwrap();
            st.host_cpu_cores = host_cores;
            for (id, reading, rss_kb) in readings {
                let Some(entry) = st.registry.tasks.get_mut(&id) else {
                    continue;
                };
                if entry.record.status != TaskStatus::Running {
                    continue;
                }
                apply_live_cpu_sample(&mut entry.record, reading, sampled_at);
                entry.record.live_rss_kb = rss_kb;
            }
            if !st.load_queue.is_empty() {
                st.load_notify.notify_one();
            }
        }
    })
}

fn apply_live_cpu_sample(
    record: &mut TaskRecord,
    reading: Option<task::LiveCpuReading>,
    sampled_at: u64,
) {
    match reading {
        Some(reading) => {
            record.live_cpu_user_ms =
                Some(record.live_cpu_user_ms.unwrap_or(0).max(reading.user_ms));
            record.live_cpu_sys_ms =
                Some(record.live_cpu_sys_ms.unwrap_or(0).max(reading.system_ms));
            record.live_cpu_percent = reading.percent;
            record.live_cpu_sampled_at = Some(sampled_at);
            record.live_cpu_stale = false;
        }
        None => {
            record.live_cpu_percent = None;
            record.live_cpu_stale = true;
        }
    }
}

/// Poll the resolved install path for this daemon's executable. A path change
/// (for example, from an npm-retired package to its stable sibling) or a file
/// replacement triggers an in-place upgrade when the candidate identity stays
/// unchanged for two polls. A failed handover is not retried until the identity
/// changes again.
#[cfg(unix)]
fn spawn_exe_watch(state: &Shared) {
    const POLL: Duration = Duration::from_secs(2);
    if crate::handover::exe_path().is_err() {
        return;
    }
    let ident = |p: &std::path::Path| {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(p)
            .ok()
            .map(|m| (m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec()))
    };
    let state2 = state.clone();
    tokio::spawn(async move {
        #[cfg(target_os = "linux")]
        let mut running = ident(std::path::Path::new("/proc/self/exe"));
        #[cfg(not(target_os = "linux"))]
        let mut running = std::env::current_exe().ok().as_deref().and_then(ident);
        let mut seen = running;
        loop {
            tokio::time::sleep(POLL).await;
            let Ok(resolved_exe) = crate::handover::exe_path() else {
                seen = None;
                continue;
            };
            let now = ident(&resolved_exe);
            if now.is_none() || now == running {
                seen = now;
                continue;
            }
            if now != seen {
                seen = now; // changed since the last poll: wait until it settles
                continue;
            }
            running = now;
            crate::handover::request(&state2, "binary-changed");
        }
    });
}

/// Mark the manager as shutting down (new hellos are refused) and run the
/// graceful shutdown as its own task.
/// Intercom drains first: idle watchers learn `unavailable` while the native
/// bridges and the tasks that may be watching are still alive.
fn begin_shutdown(
    state: &Shared,
    intercom: Option<&crate::intercom::Running>,
) -> tokio::task::JoinHandle<()> {
    state.lock().unwrap().shutdown = true;
    let s = state.clone();
    let intercom = intercom.map(|running| running.runtime.clone());
    tokio::spawn(async move {
        if let Some(runtime) = intercom {
            runtime.drain().await;
        }
        graceful_shutdown(&s).await
    })
}

// ---------------------------------------------------------------------------
// Connection handling
// ---------------------------------------------------------------------------

pub(crate) fn valid_session_id(s: &str) -> bool {
    // Session ids become directory names; keep them path-safe.
    !s.is_empty()
        && s.len() <= 128
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

fn parse_request(bytes: &[u8]) -> Result<Request, (String, String)> {
    let v: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|e| (String::new(), format!("invalid JSON: {e}")))?;
    let id = v
        .get("id")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    serde_json::from_value::<Request>(v).map_err(|e| (id, format!("bad request: {e}")))
}

/// Decrements a counter when dropped.
struct CountGuard(Arc<std::sync::atomic::AtomicUsize>);

impl CountGuard {
    fn new(c: &Arc<std::sync::atomic::AtomicUsize>) -> CountGuard {
        c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        CountGuard(c.clone())
    }
}

impl Drop for CountGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Test-clock only: client connections accepted (`clock_status`).
#[cfg(feature = "test-clock")]
static ACCEPTED_CONNECTIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Test-clock only: oversized frames the writers dropped (`clock_status`).
#[cfg(feature = "test-clock")]
static OVERSIZED_DROPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

async fn writer_task<W: tokio::io::AsyncWrite + Unpin>(
    mut w: W,
    mut rx: mpsc::Receiver<OutFrame>,
    written: Written,
    _live: CountGuard,
) {
    while let Some(frame) = rx.recv().await {
        let payload = &frame.bytes;
        // An oversized frame is dropped, not written: write_frame would
        // refuse it, and ending the writer here would leave the connection
        // mute for every later response. The frame's ack (the intercom
        // relay) gets an explicit Err so the delivery is settled instead of
        // hanging, and the writer stays alive. `respond` already
        // substitutes an error for oversized responses, so this is a last
        // line of defence.
        if payload.len() > MAX_FRAME_SIZE as usize {
            #[cfg(feature = "test-clock")]
            OVERSIZED_DROPPED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            eprintln!(
                "pi-famulus: dropped oversized outbound frame ({} bytes > {} limit)",
                payload.len(),
                MAX_FRAME_SIZE
            );
            if let Some(ack) = frame.ack {
                let _ = ack.send(Err("frame exceeds the 4 MiB limit".to_string()));
            }
            continue;
        }
        let write_result = write_frame(&mut w, payload).await;
        if let Err(e) = &write_result {
            // The connection goes mute from here; its reader still runs.
            eprintln!("pi-famulus: connection writer stopped: {e}");
        }
        // The output cursor advances only on a successful write: a failed
        // frame was not received, and the resend after a reconnect must
        // replay it.
        if write_result.is_ok() {
            if let Some((task, cursor)) = frame.output {
                // Every watch makes its entry before its first frame. None
                // here: the task was collected while this one was queued.
                if let Some(e) = written.lock().unwrap().get_mut(&task) {
                    *e = (*e).max(cursor);
                }
            }
        }
        let failed = write_result.is_err();
        if let Some(ack) = frame.ack {
            let _ = ack.send(write_result.map_err(|e| e.to_string()));
        }
        if failed {
            break;
        }
    }
}

async fn handle_conn(state: Shared, stream: crate::ipc::Incoming) {
    let (mut rd, wr) = tokio::io::split(stream);
    let (tx, rx) = mpsc::channel::<OutFrame>(1024);
    let die = Arc::new(Notify::new());
    let (writers, inflight) = {
        let st = state.lock().unwrap();
        (st.writers.clone(), st.inflight.clone())
    };
    let written: Written = Arc::new(Mutex::new(HashMap::new()));
    let writer = tokio::spawn(writer_task(
        wr,
        rx,
        written.clone(),
        CountGuard::new(&writers),
    ))
    .abort_handle();

    // ---- hello: must be the first message on the connection (§3.3) ----
    let first = match tokio::time::timeout(HELLO_TIMEOUT, read_frame(&mut rd)).await {
        Ok(Ok(Some(bytes))) => bytes,
        // EOF before hello is a readiness probe; not worth a line.
        Ok(Ok(None)) => return,
        // Closed without an answer: say why, or a client that did send its
        // hello only sees the connection drop.
        Ok(Err(e)) => {
            let home = state.lock().unwrap().home.clone();
            lifecycle::log_line(&home, &format!("connection closed before hello: {e}"));
            return;
        }
        Err(_) => {
            let home = state.lock().unwrap().home.clone();
            lifecycle::log_line(
                &home,
                &format!("connection closed: no hello within {HELLO_TIMEOUT:?}"),
            );
            return;
        }
    };
    let hello = match parse_request(&first) {
        Ok(r) => r,
        Err((id, msg)) => {
            let _ = tx.send(encode_error(&id, E_BAD_REQUEST, &msg)).await;
            return;
        }
    };
    // Test-only manual-clock requests: answered before (instead of) hello,
    // so they never count as an active connection or cancel the idle timer.
    #[cfg(feature = "test-clock")]
    if matches!(
        hello.kind,
        RequestKind::ClockStatus | RequestKind::ClockAdvance { .. }
    ) {
        respond(&tx, &hello.id, handle_clock(&state, &hello.kind).await).await;
        return;
    }
    #[cfg(feature = "test-clock")]
    if matches!(hello.kind, RequestKind::DebugCrash) {
        std::process::exit(101);
    }
    if matches!(hello.v, Some(v) if v != PROTO_VERSION) {
        let _ = tx
            .send(encode_error(
                &hello.id,
                E_VERSION,
                "unsupported protocol version",
            ))
            .await;
        return;
    }
    let (client_kind, session_id, pi_pid, info) = match hello.kind {
        RequestKind::Hello {
            client_kind,
            session_id,
            pi_pid,
            cwd,
            extension_version,
            protocol,
            role,
            session_file,
            child_id,
            token,
            pi_version,
        } => {
            if let Some(asked) = role {
                let allowed = matches!(
                    (asked, client_kind),
                    (HelloRole::Cli, ClientKind::Cli)
                        | (HelloRole::Child | HelloRole::Parent, ClientKind::Extension)
                );
                if !allowed {
                    let _ = tx
                        .send(encode_error(
                            &hello.id,
                            E_BAD_REQUEST,
                            "hello role does not match the client kind",
                        ))
                        .await;
                    return;
                }
            }
            let role = match role {
                Some(HelloRole::Child) => ConnRole::Child,
                Some(HelloRole::Cli) => ConnRole::Cli,
                _ if client_kind == ClientKind::Cli => ConnRole::Cli,
                _ => ConnRole::Parent,
            };
            (
                client_kind,
                session_id,
                pi_pid,
                HelloInfo {
                    cwd,
                    extension_version,
                    protocol,
                    role,
                    child_id,
                    token,
                    session_file,
                    pi_version,
                },
            )
        }
        _ => {
            let _ = tx
                .send(encode_error(
                    &hello.id,
                    E_BAD_REQUEST,
                    "first message must be hello",
                ))
                .await;
            return;
        }
    };
    if client_kind == ClientKind::Extension && info.role != ConnRole::Child {
        let ok = matches!(&session_id, Some(s) if valid_session_id(s)) && pi_pid.is_some();
        if !ok {
            let _ = tx
                .send(encode_error(
                    &hello.id,
                    E_BAD_REQUEST,
                    "extension hello requires session_id and pi_pid",
                ))
                .await;
            return;
        }
    }
    let mut session_id = session_id;
    if info.role == ConnRole::Child {
        let child_id = info.child_id.clone().unwrap_or_default();
        let token = info.token.clone().unwrap_or_default();
        let auth = {
            let st = state.lock().unwrap();
            st.hosted.auth_child(&child_id, &token)
        };
        match auth {
            Ok(parent) => session_id = Some(parent),
            Err(e) => {
                let _ = tx.send(encode_error(&hello.id, &e.code, &e.message)).await;
                return;
            }
        }
    }

    let (conn_id, hosted_notice) = match register_conn(
        &state,
        &tx,
        &die,
        &written,
        &writer,
        client_kind,
        session_id,
        pi_pid,
        info,
    ) {
        Ok(registered) => registered,
        Err(e) => {
            let _ = tx.send(encode_error(&hello.id, &e.code, &e.message)).await;
            return;
        }
    };
    let started_at = state.lock().unwrap().started_at_ms;
    let mut hello_frame = encode_ok(
        &hello.id,
        &HelloOk {
            version: crate::VERSION.to_string(),
            pid: std::process::id(),
            started_at,
            protocol: PROTOCOL,
            hosted: hosted_notice,
        },
    );
    if hello_frame.bytes.len() > MAX_FRAME_SIZE as usize {
        hello_frame = encode_error(
            &hello.id,
            E_INTERNAL,
            "response exceeds the 4 MiB frame limit",
        );
    }
    let _ = tx.send(hello_frame).await;
    resume_carried_watches(&state, conn_id, &tx);

    // ---- request loop (requests may be pipelined; each runs in its own task) ----
    loop {
        let frame = tokio::select! {
            f = read_frame(&mut rd) => match f {
                Ok(Some(b)) => b,
                Ok(None) => break, // EOF: the client closed
                Err(e) => {
                    // io error / oversized frame: the client sees a drop
                    let home = state.lock().unwrap().home.clone();
                    lifecycle::log_line(&home, &format!("connection {conn_id} closed: {e}"));
                    break;
                }
            },
            _ = die.notified() => break, // rebound by a newer connection
        };
        let req = match parse_request(&frame) {
            Ok(r) => r,
            Err((id, msg)) => {
                let _ = tx.send(encode_error(&id, E_BAD_REQUEST, &msg)).await;
                continue;
            }
        };
        if matches!(req.v, Some(v) if v != PROTO_VERSION) {
            let _ = tx
                .send(encode_error(
                    &req.id,
                    E_VERSION,
                    "unsupported protocol version",
                ))
                .await;
            continue;
        }
        // Intercom ops (protocol 7) are queued to the connection's own
        // worker instead of being dispatched as independent tasks: a
        // connection's ops must apply in wire order.
        if let RequestKind::Intercom { op } = req.kind {
            let id = req.id;
            match enqueue_intercom_op(&state, conn_id) {
                Ok(queue) => {
                    if queue
                        .send(IntercomOp {
                            id: id.clone(),
                            req: op,
                        })
                        .await
                        .is_err()
                    {
                        let _ = tx
                            .send(encode_error(&id, E_INTERNAL, "intercom port closed"))
                            .await;
                    }
                }
                Err(error) => {
                    let _ = tx
                        .send(encode_error(&id, &error.code, &error.message))
                        .await;
                }
            }
            continue;
        }
        let s2 = state.clone();
        let tx2 = tx.clone();
        let guard = CountGuard::new(&inflight);
        let mut park = state.lock().unwrap().park_tx.subscribe();
        if matches!(&req.kind, RequestKind::AcquireAgent { .. }) {
            // Preserve wire arrival order for admission requests on one
            // connection. Other RPCs can remain pipelined in independent tasks.
            tokio::select! {
                biased;
                _ = task::parked(&mut park) => {}
                _ = dispatch(s2, conn_id, req, tx2) => {}
            }
            drop(guard);
        } else {
            tokio::spawn(async move {
                // An in-place upgrade cancels requests at their next await and
                // leaves them unanswered: the client resends them after it
                // reconnects to the new image.
                tokio::select! {
                    biased;
                    _ = task::parked(&mut park) => {}
                    _ = dispatch(s2, conn_id, req, tx2) => {}
                }
                drop(guard);
            });
        }
    }

    // ---- disconnect (§3.2: socket close marks the session disconnected) ----
    {
        let mut st = state.lock().unwrap();
        remove_conn(&mut st, conn_id, "closed");
    }
    close_intercom_port(&state, conn_id).await;
    maybe_arm_idle_timer(&state);
}

/// Optional hello fields stored per session.
pub struct HelloInfo {
    pub cwd: Option<String>,
    pub extension_version: Option<String>,
    pub protocol: Option<u32>,
    pub role: ConnRole,
    pub child_id: Option<String>,
    pub token: Option<String>,
    pub session_file: Option<String>,
    pub pi_version: Option<String>,
}

/// Register a hello'd connection. Same-session rebind: the new connection
/// wins; the old one gets `session_rebound` and is closed (§3.3).
#[allow(clippy::too_many_arguments)]
fn register_conn(
    state: &Shared,
    tx: &OutTx,
    die: &Arc<Notify>,
    written: &Written,
    writer: &tokio::task::AbortHandle,
    kind: ClientKind,
    session_id: Option<String>,
    pi_pid: Option<u32>,
    info: HelloInfo,
) -> Result<(u64, Option<crate::proto::HostedNotice>), ProtoError> {
    let mut st = state.lock().unwrap();
    if st.shutdown {
        return Err(ProtoError::new(E_INTERNAL, SHUTTING_DOWN));
    }
    // A fresh active connection cancels any pending idle shutdown (§3.2).
    if let Some(t) = st.idle_timer.take() {
        t.abort();
    }
    let conn_id = st.next_conn_id;
    st.next_conn_id += 1;
    // Before the connection is visible, and before a rebind lets go of the
    // one it replaces: the file is never registered to neither.
    let hosted_notice = (info.role != ConnRole::Child)
        .then(|| {
            st.hosted
                .lookup(session_id.as_deref(), info.session_file.as_deref())
        })
        .flatten();
    if kind == ClientKind::Extension && info.role != ConnRole::Child {
        st.hosted
            .session_connected(conn_id, session_id.as_deref().unwrap_or(""));
    }
    if let Some(file) = info.session_file.as_deref() {
        let claimant = (info.role == ConnRole::Parent).then(|| session_id.as_deref().unwrap_or(""));
        let by_child = info.role == ConnRole::Child;
        st.hosted.open_session(conn_id, file, by_child, claimant);
    }
    if kind == ClientKind::Extension && info.role != ConnRole::Child {
        let sid = session_id.clone().unwrap_or_default();
        let old = st.sessions.get(&sid).and_then(|s| s.conn_id);
        if let Some(old_id) = old {
            if let Some(old_h) = st.conns.get(&old_id) {
                let _ = old_h
                    .tx
                    .try_send(encode_event(&EventKind::SessionRebound {}));
                old_h.die.notify_one();
            }
            remove_conn(&mut st, old_id, "rebound");
        }
        let now = now_ms();
        // `connected_at` is the first hello this manager saw for the session;
        // a reconnect (pi --resume, rebind) keeps it.
        let connected_at = st.sessions.get(&sid).map(|s| s.connected_at).unwrap_or(now);
        crate::events::emit(
            &st.home,
            Some(&sid),
            "session.connect",
            None,
            serde_json::json!({
                "pi_pid": pi_pid.unwrap_or(0),
                "cwd": info.cwd,
                "extension_version": info.extension_version,
                "protocol": info.protocol,
            }),
        );
        st.hosted.cancel_parent_close(&sid);
        st.activity_seq += 1;
        let activity = st.activity_seq;
        st.sessions.insert(
            sid,
            SessionEntry {
                pi_pid: pi_pid.unwrap_or(0),
                conn_id: Some(conn_id),
                cwd: info.cwd,
                extension_version: info.extension_version,
                protocol: info.protocol,
                connected_at,
                last_seen: now,
                activity,
                ended_clean: false,
            },
        );
    }
    if info.role == ConnRole::Child {
        if let Some(child_id) = info.child_id.clone() {
            st.hosted.set_child_conn(&child_id, Some(conn_id));
            if let Some(version) = info.pi_version.as_deref() {
                st.hosted.set_pi_version(&child_id, version);
            }
        }
    }
    st.conns.insert(
        conn_id,
        ConnHandle {
            kind,
            role: info.role,
            child_id: info.child_id.clone(),
            session_id,
            tx: tx.clone(),
            die: die.clone(),
            written: written.clone(),
            writer: writer.clone(),
            supervisor: false,
        },
    );
    Ok((conn_id, hosted_notice))
}

fn remove_conn(st: &mut DaemonState, conn_id: u64, why: &str) {
    if remove_conn_unpruned(st, conn_id, why) {
        prune_disconnected_sessions_locked(st);
    }
}

/// [`remove_conn`] without the prune. `true`: a session was disconnected, so
/// there may now be more to remember than the cap allows.
fn remove_conn_unpruned(st: &mut DaemonState, conn_id: u64, why: &str) -> bool {
    let mut disconnected = false;
    if let Some(h) = st.conns.remove(&conn_id) {
        if h.supervisor {
            let _ = st.supervision.send(SupervisionRequest {
                reload: false,
                reply: None,
            });
        }
        st.hosted.drop_conn(conn_id);
        if h.role != ConnRole::Child {
            if let Some(sid) = h.session_id.clone() {
                let owns = st.sessions.get(&sid).and_then(|s| s.conn_id) == Some(conn_id);
                if owns && why == "closed" {
                    let ended_clean = st.sessions.get(&sid).is_some_and(|s| s.ended_clean);
                    let grace = crate::hosted::parent_disconnect_grace_ms(&st.home);
                    if ended_clean || grace == 0 {
                        st.hosted.cancel_parent_close(&sid);
                        st.hosted.on_parent_closed(&sid);
                    } else {
                        let deadline = st.clock.now_ms().saturating_add(grace);
                        st.hosted.schedule_parent_close(&sid, deadline);
                    }
                }
            }
        }
        if let Some(sid) = &h.session_id {
            let home = st.home.clone();
            let owns = st
                .sessions
                .get(sid)
                .is_some_and(|s| s.conn_id == Some(conn_id));
            if owns && why == "closed" {
                finalize_queued_shells_for_session(st, sid, "session-closed");
            }
            if let Some(s) = st.sessions.get_mut(sid) {
                if s.conn_id == Some(conn_id) {
                    disconnected = true;
                    st.activity_seq += 1;
                    s.activity = st.activity_seq;
                    s.conn_id = None; // session now disconnected (§3.2)
                    s.last_seen = now_ms();
                    let reason = disconnect_reason(why, s);
                    s.ended_clean = false;
                    crate::events::emit(
                        &home,
                        Some(sid),
                        "session.disconnect",
                        None,
                        serde_json::json!({ "reason": reason }),
                    );
                }
            }
        }
        for t in st.registry.tasks.values_mut() {
            t.watchers.remove(&conn_id);
        }
        st.load_notify.notify_one();
    }
    disconnected
}

/// A session's subscription to carry over an upgrade, and how far its
/// connection's writer got (known only once the writers have flushed).
#[cfg_attr(windows, allow(dead_code))]
pub struct Carried {
    task_id: String,
    session_id: String,
    written: Written,
}

/// Close every client connection (an in-place upgrade). Returns the output
/// subscriptions to carry over and the connections' writers; call
/// [`carry_watches`] once the writers flushed or were aborted.
#[cfg_attr(windows, allow(dead_code))]
pub fn close_all_connections(
    state: &Shared,
    why: &str,
) -> (Vec<Carried>, Vec<tokio::task::AbortHandle>) {
    let mut st = state.lock().unwrap();
    let conns: HashMap<u64, (Option<String>, Written)> = st
        .conns
        .iter()
        .map(|(id, h)| (*id, (h.session_id.clone(), h.written.clone())))
        .collect();
    let writers = st.conns.values().map(|h| h.writer.clone()).collect();
    let mut carried = Vec::new();
    for (tid, e) in st.registry.tasks.iter_mut() {
        for w in std::mem::take(&mut e.watchers) {
            if let Some((Some(sid), written)) = conns.get(&w) {
                carried.push(Carried {
                    task_id: tid.clone(),
                    session_id: sid.clone(),
                    written: written.clone(),
                });
            }
        }
    }
    let ids: Vec<u64> = st.conns.keys().copied().collect();
    for id in ids {
        if let Some(h) = st.conns.get(&id) {
            h.die.notify_one();
        }
        remove_conn_unpruned(&mut st, id, why);
    }
    prune_disconnected_sessions_locked(&mut st);
    (carried, writers)
}

/// Remember each carried subscription with the cursor its connection was
/// really written up to: what it did not receive is replayed when the
/// session reconnects.
#[cfg_attr(windows, allow(dead_code))]
pub fn carry_watches(state: &Shared, carried: Vec<Carried>) {
    let mut st = state.lock().unwrap();
    for c in carried {
        let Some(e) = st.registry.tasks.get_mut(&c.task_id) else {
            continue;
        };
        let cursor = c
            .written
            .lock()
            .unwrap()
            .get(&c.task_id)
            .copied()
            .unwrap_or(0);
        match e
            .watch_sessions
            .iter_mut()
            .find(|(s, _)| *s == c.session_id)
        {
            Some((_, at)) => *at = (*at).min(cursor),
            None => e.watch_sessions.push((c.session_id, cursor)),
        }
    }
}

/// Most bytes a reconnecting session is sent as missed output per task
/// (8 MiB). Beyond that it catches up with `output(cursor)` itself.
const REPLAY_MAX: u64 = 8 * 1024 * 1024;

/// A session reconnecting after an in-place upgrade gets its output
/// subscriptions back, plus the output it missed while away (from where
/// the old image stopped pushing up to what the fanout has pushed since).
///
/// All of it happens under the state lock, which the fanout also holds to
/// pick its targets, and which `close_all_connections` holds: the replayed
/// events are queued on the connection before any later fanout chunk, and a
/// second upgrade cannot cut a replay in half (it would record a cursor past
/// what the connection got).
fn resume_carried_watches(state: &Shared, conn_id: u64, tx: &OutTx) {
    let mut st = state.lock().unwrap();
    let Some(sid) = st.conns.get(&conn_id).and_then(|h| h.session_id.clone()) else {
        return;
    };
    let st_conns_written = st.conns.get(&conn_id).map(|h| h.written.clone());
    for (tid, e) in st.registry.tasks.iter_mut() {
        let Some(i) = e.watch_sessions.iter().position(|(s, _)| *s == sid) else {
            continue;
        };
        let (_, from) = e.watch_sessions.remove(i);
        e.watchers.insert(conn_id);
        if let Some(h) = st_conns_written.as_ref() {
            h.lock().unwrap().insert(tid.clone(), from);
        }
        let to = e.delivered_cursor;
        let path = e.record.output_path.clone();
        queue_output_replay(tx, tid, &path, from, to, e.monitor.as_ref());
    }
}

/// §3.2: sweep gone sessions and finished tasks at startup and then every
/// `gc::interval_ms` of the shorter retention. Retentions are read once per
/// Sessions that must not be evicted from daemon RAM or swept from disk:
/// currently connected sessions, sessions owning running/lingering tasks,
/// and sessions owning warm hosted subagents.
pub(crate) fn active_session_ids_locked(st: &DaemonState) -> HashSet<String> {
    active_session_ids_with(st, &st.hosted.warm_children())
}

/// [`active_session_ids_locked`] over a list of warm children already read.
fn active_session_ids_with(st: &DaemonState, warm: &[(String, String)]) -> HashSet<String> {
    let mut keep: HashSet<String> = st
        .sessions
        .iter()
        .filter(|(_, s)| s.conn_id.is_some())
        .map(|(sid, _)| sid.clone())
        .collect();
    for e in st.registry.tasks.values() {
        if e.record.status == TaskStatus::Running || e.owns_live_group() {
            keep.insert(e.record.session_id.clone());
        }
    }
    keep.extend(warm.iter().map(|(_, parent)| parent.clone()));
    keep
}

/// Cap disconnected, workless sessions in `st.sessions` to
/// [`DISCONNECTED_SESSIONS_MEM_MAX`], dropping the longest unseen first.
/// Decouples daemon RAM and `StatusOk` from disk retention.
pub(crate) fn prune_disconnected_sessions_locked(st: &mut DaemonState) {
    let disconnected = st.sessions.values().filter(|s| s.conn_id.is_none()).count();
    if disconnected <= DISCONNECTED_SESSIONS_MEM_MAX {
        return;
    }
    let keep = active_session_ids_locked(st);
    let working = keep
        .iter()
        .filter(|sid| st.sessions.get(*sid).is_some_and(|s| s.conn_id.is_none()))
        .count();
    let excess = (disconnected - working).saturating_sub(DISCONNECTED_SESSIONS_MEM_MAX);
    if excess == 0 {
        return;
    }
    let mut evictable: Vec<(u64, &String)> = st
        .sessions
        .iter()
        .filter(|(sid, _)| !keep.contains(*sid))
        .map(|(sid, s)| (s.last_seen, sid))
        .collect();
    evictable.sort_unstable();
    let gone: Vec<String> = evictable
        .into_iter()
        .take(excess)
        .map(|(_, sid)| sid.clone())
        .collect();
    for sid in gone {
        if let Some(evicted) = st.sessions.remove(&sid) {
            st.evicted_activity = st.evicted_activity.max(evicted.activity);
        }
    }
}

/// daemon.
fn spawn_session_gc(state: &Shared) {
    let (home, clock) = {
        let st = state.lock().unwrap();
        (st.home.clone(), st.clock.clone())
    };
    let read = |r: Result<u64, String>, default: u64| match r {
        Ok(ms) => ms,
        Err(e) => {
            lifecycle::log_line(&home, &format!("config: {e}; using the default"));
            default
        }
    };
    let retention = read(
        crate::gc::retention_ms(&home),
        crate::gc::DEFAULT_RETENTION_MS,
    );
    let empty_retention = read(
        crate::gc::empty_retention_ms(&home, retention),
        crate::gc::DEFAULT_EMPTY_RETENTION_MS.min(retention),
    );
    let task_retention = read(
        crate::gc::task_retention_ms(&home),
        crate::gc::DEFAULT_TASK_RETENTION_MS,
    );
    let agent_retention = read(
        crate::gc::parked_agent_retention_ms(&home),
        crate::gc::DEFAULT_PARKED_AGENT_RETENTION_MS,
    );
    let subagent_session_retention = read(
        crate::gc::subagent_session_retention_ms(&home),
        crate::gc::DEFAULT_SUBAGENT_SESSION_RETENTION_MS,
    );
    let every = Duration::from_millis(crate::gc::interval_ms(
        retention
            .min(task_retention)
            .min(empty_retention)
            .min(crate::gc::FAST_SWEEP_INTERVAL_MS),
    ));
    let first_wait = every.min(FIRST_SWEEP_MAX);
    let sweeper = Arc::new(SessionSweeper {
        sweep_from_ms: clock.now_ms() + first_wait.as_millis() as u64,
        retention_ms: retention,
        empty_retention_ms: empty_retention,
        archive_retention_ms: subagent_session_retention,
        migration: Default::default(),
        swept: Default::default(),
        idle_sweep: Default::default(),
    });
    state.lock().unwrap().sweeper = Some(sweeper.clone());
    // Discovered by the load, before this daemon accepted anyone.
    if let Ok(mut migration) = sweeper.migration.try_lock() {
        *migration = state.lock().unwrap().hosted.take_migration();
    }
    let state2 = state.clone();
    tokio::spawn(async move {
        // deferred: holding the startup task and record sweeps, and the trims at a park, until the reconnect grace has passed, as the session, migration and archive sweeps are | impact: seconds after a restart, finished tasks and parked records past their retention or cap go although their pi has not reconnected | trigger: a report of a task or a parked child gone right after a crash restart
        // Startup sweeps run asynchronously so startup/handover accepts connections
        // immediately. The session sweep is not among them: after a crash, live
        // sessions have not reconnected yet, so it waits one interval, or
        // `FIRST_SWEEP_MAX`.
        let trash_home = home.clone();
        let _ = tokio::task::spawn_blocking(move || crate::gc::empty_trash(&trash_home)).await;
        run_task_gc(&state2, task_retention).await;
        // No archive sweep yet: a live pi may not have said what it has open.
        run_agent_gc(&state2, agent_retention, None).await;
        let mut wait = first_wait;
        loop {
            clock.sleep("gc", wait).await;
            wait = every;
            if state2.lock().unwrap().shutdown {
                break;
            }
            {
                let st = state2.lock().unwrap();
                if !st.sweeps_held() {
                    st.hosted.prune_claims();
                }
            }
            run_session_gc(&state2, retention, empty_retention, usize::MAX).await;
            run_session_migration(
                &state2,
                &mut *sweeper.migration.lock().await,
                SESSION_MIGRATION_BATCH,
            )
            .await;
            run_task_gc(&state2, task_retention).await;
            run_agent_gc(&state2, agent_retention, Some(subagent_session_retention)).await;
        }
    });
}

/// What session GC, migration and the archive sweep need, for the periodic loop and for the
/// sweep before an idle shutdown.
struct SessionSweeper {
    retention_ms: u64,
    empty_retention_ms: u64,
    archive_retention_ms: u64,
    migration: Arc<tokio::sync::Mutex<Option<crate::hosted::session_migration::Migration>>>,
    /// Before this, on the daemon clock, the idle-exit sweep removes and moves
    /// no session directory or file: the pis of a daemon just started have not
    /// said what they have open. It is when the periodic loop first sweeps.
    sweep_from_ms: u64,
    /// Held by the idle-exit sweep under way.
    idle_sweep: tokio::sync::Mutex<()>,
    /// A session sweep has completed in this daemon lifetime.
    swept: std::sync::atomic::AtomicBool,
}

/// A daemon that only ever serves short pi invocations idles out before its
/// first tick, so it sweeps once, within the caps, on the way out.
async fn sweep_before_idle_exit(state: Shared) {
    let Some(sweeper) = state.lock().unwrap().sweeper.clone() else {
        return;
    };
    // One at a time: a later idle period waits for the sweep of an earlier
    // one, which may be waiting below, and does not exit past it.
    let _one = sweeper.idle_sweep.lock().await;
    if sweeper.swept.load(std::sync::atomic::Ordering::Acquire) {
        return;
    }
    let (home, clock) = {
        let st = state.lock().unwrap();
        (st.home.clone(), st.clock.clone())
    };
    let early = sweeper.sweep_from_ms.saturating_sub(clock.now_ms());
    if early > 0 {
        // The exit waits for the grace only if there is something to do.
        if !anything_to_sweep(&state, &sweeper).await {
            return;
        }
        clock
            .sleep("sweep-grace", Duration::from_millis(early))
            .await;
    }
    run_session_gc(
        &state,
        sweeper.retention_ms,
        sweeper.empty_retention_ms,
        IDLE_SWEEP_MAX_SESSIONS,
    )
    .await;
    run_session_migration(
        &state,
        &mut *sweeper.migration.lock().await,
        IDLE_SWEEP_MAX_MIGRATIONS,
    )
    .await;
    let retention_ms = sweeper.archive_retention_ms;
    let (hosted, held) = {
        let st = state.lock().unwrap();
        (st.hosted.clone(), st.sweeps_held())
    };
    if held {
        return;
    }
    let removed = tokio::task::spawn_blocking(move || {
        let removed = sweep_session_archive(&home, &hosted, retention_ms, IDLE_SWEEP_MAX_ARCHIVES);
        crate::gc::empty_trash(&home);
        removed
    })
    .await
    .unwrap_or_default();
    // Not under the state lock, which a temporary guard would keep.
    let home = state.lock().unwrap().home.clone();
    log_removed_archives(&home, removed);
}

/// Whether a sweep now would find a session to remove, a directory to migrate
/// from, or an expired session archive. Reads and changes nothing on disk.
async fn anything_to_sweep(state: &Shared, sweeper: &SessionSweeper) -> bool {
    let migrating = sweeper.migration.lock().await;
    if migrating.as_ref().is_some_and(|m| m.has_directories()) {
        return true;
    }
    drop(migrating);
    let (home, keep) = {
        let st = state.lock().unwrap();
        (st.home.clone(), active_session_ids_locked(&st))
    };
    let (retention, empty, archive) = (
        sweeper.retention_ms,
        sweeper.empty_retention_ms,
        sweeper.archive_retention_ms,
    );
    tokio::task::spawn_blocking(move || {
        !crate::gc::scan_subagent_sessions(&home, archive).is_empty()
            || !crate::gc::scan_tiered(&home, &keep, retention, empty, &mut Default::default())
                .is_empty()
    })
    .await
    .unwrap_or_default()
}

/// Move up to `limit` expired subagent session archives that nothing uses to
/// the trash. Returns how many.
fn sweep_session_archive(
    home: &std::path::Path,
    hosted: &crate::hosted::Hosted,
    retention_ms: u64,
    limit: usize,
) -> usize {
    let cold = crate::gc::scan_subagent_sessions(home, retention_ms);
    hosted
        .commit_archive_removals(&cold, retention_ms, limit)
        .unwrap_or_else(|e| {
            lifecycle::log_line(
                home,
                &format!("gc: session archives kept: claimed sessions: {e}"),
            );
            0
        })
}

// deferred: log lines still written under the state lock on error paths (a tee that does not start, a hung shell start, a record that cannot be persisted, a claim that cannot be saved at a Hello) | impact: a log write that stalls stalls every request | trigger: a report of a daemon hanging with a slow or full disk
fn log_removed_archives(home: &std::path::Path, removed: usize) {
    if removed > 0 {
        lifecycle::log_line(
            home,
            &format!("gc: removed {removed} expired subagent session archive(s)"),
        );
    }
}

/// What task GC needs of a task it retires. Not the record: up to 2,000 of
/// those, each with a command of up to 256 KiB, are too much to clone per tick
/// under the state lock.
struct ExpiredTask {
    task_id: String,
    session_id: String,
    output_path: String,
}

/// The finished tasks GC retires: past `retention_ms`, then the oldest beyond
/// the per-session and global caps. Tasks with live process groups never are.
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
    // Per-session FIFO cap, then global FIFO cap.
    let mut survivors: Vec<(u64, &TaskRecord)> = Vec::new();
    for (_, mut list) in by_session {
        if list.len() > crate::gc::MAX_FINISHED_TASKS_PER_SESSION {
            list.sort_by_key(|(ts, _)| *ts);
            let excess = list.len() - crate::gc::MAX_FINISHED_TASKS_PER_SESSION;
            expired.extend(list.drain(..excess).map(|(_, r)| r));
        }
        survivors.extend(list);
    }
    if survivors.len() > crate::gc::MAX_FINISHED_TASKS_GLOBAL {
        survivors.sort_by_key(|(ts, _)| *ts);
        let excess = survivors.len() - crate::gc::MAX_FINISHED_TASKS_GLOBAL;
        expired.extend(survivors.into_iter().take(excess).map(|(_, r)| r));
    }
    expired
        .into_iter()
        .map(|r| ExpiredTask {
            task_id: r.task_id.clone(),
            session_id: r.session_id.clone(),
            output_path: r.output_path.clone(),
        })
        .collect()
}

/// Most legacy child session files moved per GC tick.
const SESSION_MIGRATION_BATCH: usize = 1_000;

/// One migration pass, until one leaves nothing to do. Waits out the
/// post-upgrade grace like the session sweep.
async fn run_session_migration(
    state: &Shared,
    migration: &mut Option<crate::hosted::session_migration::Migration>,
    limit: usize,
) {
    let (hosted, home) = {
        let st = state.lock().unwrap();
        if st.sweeps_held() {
            return;
        }
        (st.hosted.clone(), st.home.clone())
    };
    let Some(mut running) = migration.take() else {
        return;
    };
    let pass = tokio::task::spawn_blocking(move || {
        running.pass(&hosted, now_ms(), limit);
        (!running.done).then_some(running)
    })
    .await;
    *migration = match pass {
        Ok(next) => next,
        Err(e) => {
            lifecycle::log_line(
                &home,
                &format!("session migration: pass failed, retrying next tick: {e}"),
            );
            // What it knew is on disk (`session-migration.json`).
            tokio::task::spawn_blocking(move || {
                crate::hosted::session_migration::Migration::discover(&home)
            })
            .await
            .ok()
        }
    };
}

/// Delete finished task files past `retention_ms` OR beyond per-session/global
/// FIFO caps (`MAX_FINISHED_TASKS_PER_SESSION` / `MAX_FINISHED_TASKS_GLOBAL`),
/// outside `state.lock()`. Tasks with live process groups are never touched.
async fn run_task_gc(state: &Shared, retention_ms: u64) {
    let (home, candidates) = {
        let st = state.lock().unwrap();
        if st.sweeps_held() {
            return;
        }
        let expired = expired_finished_tasks(st.registry.tasks.values(), now_ms(), retention_ms);
        (st.home.clone(), expired)
    };
    if candidates.is_empty() {
        return;
    }
    let home_sweep = home.clone();
    let gate = state.lock().unwrap().hosted.gate();
    // Delete files off the async runtime with `state.lock()` released.
    let removed: Vec<String> = tokio::task::spawn_blocking(move || {
        candidates
            .into_iter()
            .filter(|r| {
                let Some(_pass) = gate.pass() else {
                    return false;
                };
                let output = PathBuf::from(&r.output_path);
                remove_file_if_present(&crate::task::stderr_path_for(&output))
                    && remove_file_if_present(&output)
                    && remove_file_if_present(&registry::task_json_path(
                        &home_sweep,
                        &r.session_id,
                        &r.task_id,
                    ))
            })
            .map(|r| r.task_id)
            .collect()
    })
    .await
    .unwrap_or_default();
    if removed.is_empty() {
        return;
    }
    {
        let mut st = state.lock().unwrap();
        for id in &removed {
            st.registry.tasks.remove(id);
        }
        forget_cursors(&st, &removed);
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

/// Drop collected tasks from every connection's written-cursor map.
fn forget_cursors(st: &DaemonState, task_ids: &[String]) {
    for conn in st.conns.values() {
        let mut written = conn.written.lock().unwrap();
        for id in task_ids {
            written.remove(id);
        }
    }
}

/// Remove a file, treating "already gone" as success.
fn remove_file_if_present(path: &std::path::Path) -> bool {
    match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// Most session removals committed per hold of the state lock.
const SESSION_GC_COMMIT_BATCH: usize = 256;

/// The point where a session removal becomes real. Under the state lock, so a
/// Hello lands wholly before or after it: each candidate chosen since `since`
/// has its directory renamed into the trash for the caller to delete off-lock
/// ([`crate::gc::empty_trash`]), and the session and its tasks leave memory.
/// Returns the ids removed.
///
/// Spared: sessions active now, sessions that connected or disconnected after
/// `since` (`activity_seq` before the scan; one no longer in memory may have,
/// if any evicted since did), sessions whose owning pi is alive
/// ([`crate::gc::owner_alive`]), sessions whose agent records may have changed
/// since the scan found no wake owed
/// ([`crate::gc::Candidate::records_unchanged`]; a later sweep reads them
/// again), and all of them during the post-upgrade grace (`hold_idle`), when
/// restored sessions have not reconnected yet. No agent record is read here.
///
/// A pi outside this daemon's lock may write between those looks and the
/// rename, so the directory is looked at once more where it then is, and put
/// back if an owner appeared or the records changed. One whose path has been
/// made anew with anything in it by then stays in the trash, not to be
/// emptied, and is added to `stranded`.
fn commit_session_removals(
    st: &mut DaemonState,
    batch: &[crate::gc::Candidate],
    since: u64,
    stranded: &mut Vec<PathBuf>,
) -> Vec<String> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let gate = st.hosted.gate();
    let Some(_pass) = gate.pass() else {
        return Vec::new();
    };
    if st.upgrading || st.hold_idle {
        return Vec::new();
    }
    let active = active_session_ids_locked(st);
    let trash = crate::gc::trash_dir(&st.home);
    let mut removed = Vec::new();
    for c in batch {
        let seen_since = st
            .sessions
            .get(&c.sid)
            .map_or(st.evicted_activity, |s| s.activity)
            > since;
        // The owner before the records: a pi records the wake before it lets
        // go of its marker, so one found gone has written all it will.
        if seen_since
            || active.contains(&c.sid)
            || crate::gc::owner_alive(&c.path)
            || !c.records_unchanged()
        {
            continue;
        }
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        #[cfg(test)]
        if let Some(hook) = &st.gc_commit_hook {
            hook(false, &c.path);
        }
        let name = format!("{}-{seq}", now_ms());
        // Held: another sweep may be emptying the trash.
        let held = trash.join(format!("{}{}-{name}", crate::gc::HELD_PREFIX, c.sid));
        if std::fs::rename(&c.path, &held).is_err() {
            continue;
        }
        #[cfg(test)]
        if let Some(hook) = &st.gc_commit_hook {
            hook(true, &c.path);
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
        let mut tasks = Vec::new();
        st.registry.tasks.retain(|id, e| {
            let keep = !gone.contains(&e.record.session_id);
            if !keep {
                tasks.push(id.clone());
            }
            keep
        });
        forget_cursors(st, &tasks);
        st.sessions.retain(|sid, _| !gone.contains(sid));
    }
    removed
}

/// One session GC, removing at most `limit` sessions.
async fn run_session_gc(state: &Shared, retention_ms: u64, empty_retention_ms: u64, limit: usize) {
    // Snapshot active sessions and release `state.lock()` BEFORE scanning on
    // disk so a large `sessions/` directory never blocks RPCs or heartbeats.
    let (home, keep, since, cache) = {
        let mut st = state.lock().unwrap();
        // Nothing could be committed: do not scan for nothing.
        if st.sweeps_held() {
            return;
        }
        prune_disconnected_sessions_locked(&mut st);
        (
            st.home.clone(),
            active_session_ids_locked(&st),
            st.activity_seq,
            st.gc_cache.clone(),
        )
    };
    let home_sweep = home.clone();
    let state_sweep = state.clone();
    let removed = tokio::task::spawn_blocking(move || {
        let found = crate::gc::scan_tiered(
            &home_sweep,
            &keep,
            retention_ms,
            empty_retention_ms,
            &mut cache.lock().unwrap(),
        );
        // Once for the sweep, and before the state lock is taken. Without it
        // every rename fails and the sessions stay.
        let _ = std::fs::create_dir_all(crate::gc::trash_dir(&home_sweep));
        let mut removed = Vec::new();
        // The limit is of removals: what the commit spares does not use it up.
        let mut stranded = Vec::new();
        let mut rest = &found[..];
        while !rest.is_empty() && removed.len() < limit {
            let next = rest
                .len()
                .min(SESSION_GC_COMMIT_BATCH)
                .min(limit - removed.len());
            let (batch, after) = rest.split_at(next);
            rest = after;
            let mut st = state_sweep.lock().unwrap();
            removed.extend(commit_session_removals(
                &mut st,
                batch,
                since,
                &mut stranded,
            ));
        }
        // Off the state lock.
        for held in stranded {
            crate::lifecycle::log_line(
                &home_sweep,
                &format!(
                    "gc: a session directory written to as it was removed is left in the trash: {}",
                    held.display()
                ),
            );
        }
        crate::gc::empty_trash(&home_sweep);
        removed
    })
    .await
    .unwrap_or_default();
    if let Some(sweeper) = &state.lock().unwrap().sweeper {
        sweeper
            .swept
            .store(true, std::sync::atomic::Ordering::Release);
    }
    if removed.is_empty() {
        return;
    }
    prune_disconnected_sessions_locked(&mut state.lock().unwrap());
    lifecycle::log_line(
        &home,
        &format!(
            "gc: removed {} gone session(s): {}",
            removed.len(),
            crate::gc::log_ids(&removed)
        ),
    );
    let sample: Vec<&str> = removed
        .iter()
        .take(crate::gc::LOG_IDS)
        .map(String::as_str)
        .collect();
    crate::events::emit(
        &home,
        None,
        "session.gc",
        None,
        serde_json::json!({
            "removed": sample,
            "removed_count": removed.len(),
            "truncated": removed.len() > crate::gc::LOG_IDS,
            "retention_ms": retention_ms,
        }),
    );
}

/// Sweep expired/excess parked hosted agent control records (`agents/<id>.json`
/// and `agents/prompts/<id>.md`) and expired cold subagent Pi session archives
/// (`agents/sessions/*.jsonl`, default 60d retention for plugin debugging).
async fn run_agent_gc(
    state: &Shared,
    parked_retention_ms: u64,
    subagent_session_retention_ms: Option<u64>,
) {
    // Everything below unlinks files: none of it under the state lock.
    let (home, hosted) = {
        let st = state.lock().unwrap();
        if st.sweeps_held() {
            return;
        }
        (st.home.clone(), st.hosted.clone())
    };
    let home_sweep = home.clone();
    let (removed_parked, removed_cold_sessions) = tokio::task::spawn_blocking(move || {
        // First, so eviction knows whether claims are safe without records.
        let claimed = hosted.claimed_files();
        let mut ids = hosted.evict_parked_for_gc(
            parked_retention_ms,
            crate::gc::MAX_PARKED_AGENTS,
            crate::gc::MAX_PARKED_AGENTS_PER_SESSION,
            now_ms(),
        );
        // Taken before the ids: records written from here on are not in them.
        let ids_at = now_ms();
        let keep_ids = hosted.all_ids();
        let chosen = crate::gc::scan_agent_records_at(
            &home_sweep,
            &keep_ids,
            parked_retention_ms,
            crate::gc::MAX_PARKED_AGENTS_PER_SESSION,
            crate::gc::MAX_PARKED_AGENTS,
            ids_at,
            claimed.is_ok(),
        );
        ids.extend(hosted.commit_record_removals(&chosen));
        let gate = hosted.gate();
        if let Some(_pass) = gate.pass() {
            crate::gc::sweep_orphan_prompts(&home_sweep, &keep_ids, ids_at);
        }
        ids.sort();
        ids.dedup();
        let cold_sessions = subagent_session_retention_ms.map_or(0, |ms| {
            sweep_session_archive(&home_sweep, &hosted, ms, usize::MAX)
        });
        crate::gc::empty_trash(&home_sweep);
        (ids, cold_sessions)
    })
    .await
    .unwrap_or_default();
    if !removed_parked.is_empty() {
        lifecycle::log_line(
            &home,
            &format!(
                "gc: removed {} parked agent(s): {}",
                removed_parked.len(),
                crate::gc::log_ids(&removed_parked)
            ),
        );
    }
    log_removed_archives(&home, removed_cold_sessions);
}

fn release_settled_sibling_permit(st: &mut DaemonState, notice: &crate::hosted::Notice) {
    let _ = (st, notice);
}
fn start_agent_loops(state: &Shared) {
    let rx = state.lock().unwrap().agent_notices.take();
    if let Some(mut rx) = rx {
        let state = state.clone();
        tokio::spawn(async move {
            while let Some(notice) = rx.recv().await {
                // Before the lock: an oversized event is copied and
                // serialised several times over. This loop alone sends them,
                // one at a time, so their order holds.
                let frame = encode_bounded_event(&notice.event);
                {
                    let mut st = state.lock().unwrap();
                    release_settled_sibling_permit(&mut st, &notice);
                    let mut targets = Vec::new();
                    if let Some(session) = st.sessions.get(&notice.parent_session) {
                        if let Some(conn_id) = session.conn_id {
                            targets.push(conn_id);
                        }
                    }
                    if let Some(conn_id) = st.hosted.child_of_conn(&notice.child_id) {
                        targets.push(conn_id);
                    }
                    targets.extend(st.hosted.watcher_ids(&notice.child_id));
                    targets.sort_unstable();
                    targets.dedup();
                    for conn_id in targets {
                        if let Some(conn) = st.conns.get(&conn_id) {
                            let _ = conn.tx.try_send(OutFrame::plain(frame.bytes.clone()));
                        }
                    }
                };
                if matches!(
                    &notice.event,
                    EventKind::AgentState { activity, .. } if activity == "failed"
                ) {
                    stop_child_bash_of(&state, &notice.child_id);
                }
            }
        });
    }
    let state = state.clone();
    tokio::spawn(async move {
        loop {
            let clock = state.lock().unwrap().clock.clone();
            clock
                .sleep("agent-retention", Duration::from_millis(250))
                .await;
            if state.lock().unwrap().shutdown {
                break;
            }
            let home = {
                let st = state.lock().unwrap();
                let now = st.clock.now_ms();
                for sid in st.hosted.tick(now) {
                    st.hosted.on_parent_closed(&sid);
                }
                st.home.clone()
            };
            crate::lifecycle::rotate_home_logs(&home);
            // Not every way a child stops being warm closes a connection.
            maybe_arm_idle_timer(&state);
        }
    });
}

impl DaemonState {
    /// Whether a sweep may not start: what it chose could not be committed
    /// (a quiesce, the grace after one), or the daemon is on its way out.
    fn sweeps_held(&self) -> bool {
        self.shutdown || self.upgrading || self.hold_idle
    }
}

/// Whether something keeps the daemon from shutting down for idleness.
fn idle_exit_blocked(st: &DaemonState) -> bool {
    let session_conn = st.conns.values().any(|c| c.role != ConnRole::Child);
    let warm = st.hosted.warm_count() > 0;
    st.shutdown || st.upgrade_claimed || st.upgrading || st.hold_idle || session_conn || warm
}

/// §3.2: arm the 5s idle timer when the last parent/cli connection went away
/// and no hosted subagent is still warm.
///
/// The timer decides only while it is still the one in `idle_timer`: a hello
/// or an upgrade takes it out. Whatever it decides, it leaves the slot empty,
/// so a later idle period can arm again.
pub fn maybe_arm_idle_timer(state: &Shared) {
    let mut st = state.lock().unwrap();
    if idle_exit_blocked(&st) || st.idle_timer.is_some() {
        return;
    }
    let state2 = state.clone();
    let clock = st.clock.clone();
    st.idle_timer = Some(tokio::spawn(async move {
        clock.sleep("idle", IDLE_SHUTDOWN).await;
        // Its own task: an abort of this timer does not cut the sweep short.
        let _ = tokio::spawn(sweep_before_idle_exit(state2.clone())).await;
        let fired = {
            let mut st = state2.lock().unwrap();
            if st.idle_timer.as_ref().map(|t| t.id()) != Some(tokio::task::id()) {
                return;
            }
            st.idle_timer = None;
            // Asked again: the sweep takes time.
            (!idle_exit_blocked(&st)).then(|| {
                st.shutdown = true;
                (st.home.clone(), st.shutdown_notify.clone())
            })
        };
        if let Some((home, notify)) = fired {
            lifecycle::log_line(&home, "no active connections for 5s; graceful shutdown");
            notify.notify_one();
        }
    }));
}

// ---------------------------------------------------------------------------
// Request dispatch
// ---------------------------------------------------------------------------

async fn dispatch(state: Shared, conn_id: u64, req: Request, tx: OutTx) {
    let _ = conn_id;
    let id = req.id;
    match req.kind {
        RequestKind::Hello { .. } => {
            let _ = tx
                .send(encode_error(
                    &id,
                    E_BAD_REQUEST,
                    "connection already said hello",
                ))
                .await;
        }
        RequestKind::Start {
            kind,
            command,
            cwd,
            env,
            timeout_ms,
            origin,
            key,
            label,
            shell,
            script_lease,
            ..
        } => {
            let spec = StartSpec {
                kind,
                command,
                cwd,
                env,
                timeout_ms,
                origin,
                key,
                label,
                shell,
                script_lease,
            };
            respond(&tx, &id, handle_start(&state, conn_id, spec)).await
        }
        RequestKind::RevokeScriptLease { lease_id } => {
            respond(
                &tx,
                &id,
                handle_revoke_script_lease(&state, conn_id, &lease_id),
            )
            .await
        }
        RequestKind::MarkBackground { task_id } => {
            respond(&tx, &id, handle_mark_background(&state, conn_id, &task_id)).await
        }
        RequestKind::Wait { task_id, budget_ms } => {
            respond(
                &tx,
                &id,
                handle_wait(&state, conn_id, &task_id, budget_ms).await,
            )
            .await
        }
        RequestKind::Output {
            task_id,
            cursor,
            max_bytes,
        } => {
            respond(
                &tx,
                &id,
                handle_output(&state, conn_id, &task_id, cursor, max_bytes),
            )
            .await
        }
        RequestKind::Stop { task_id, reason } => {
            respond(
                &tx,
                &id,
                handle_stop(&state, conn_id, &task_id, reason.as_deref()),
            )
            .await
        }
        RequestKind::List {
            all,
            session_id,
            paged,
            after,
            task_ids,
            exclude_child_bash,
            running_only,
            ended_since_ms,
            include_ids,
        } => {
            respond(
                &tx,
                &id,
                handle_list(
                    &state,
                    conn_id,
                    ListFilter {
                        _all: all,
                        session_id,
                        paged,
                        after,
                        task_ids,
                        exclude_child_bash,
                        running_only,
                        ended_since_ms,
                        include_ids,
                    },
                ),
            )
            .await
        }
        RequestKind::Watch { task_id } => {
            // Catch-up must be queued under the state lock (with the ok),
            // or a live fanout chunk can overtake the replay and leave a
            // gap at the start of the stream.
            if let Err(error) = handle_watch_on(&state, conn_id, &task_id, &id).await {
                respond::<UnitOk>(&tx, &id, Err(error)).await;
            }
        }
        RequestKind::Unwatch { task_id } => {
            respond(&tx, &id, handle_unwatch(&state, conn_id, &task_id)).await
        }
        RequestKind::ShutdownSession => {
            respond(&tx, &id, handle_shutdown_session(&state, conn_id)).await
        }
        RequestKind::Status {
            include_sessions,
            include_disconnected,
        } => {
            respond(
                &tx,
                &id,
                handle_status(&state, conn_id, include_sessions, include_disconnected),
            )
            .await
        }
        RequestKind::AcquireAgent { child_id, .. } => {
            let _ = child_id;
            respond(
                &tx,
                &id,
                Ok(AgentAdmissionOk {
                    granted: true,
                    rejection: None,
                    queued_behind: None,
                }),
            )
            .await;
        }
        RequestKind::CancelAcquireAgent { .. } => {
            respond::<UnitOk>(&tx, &id, Ok(UnitOk {})).await;
        }
        RequestKind::CapacityChanged => {
            drain_load_queue(&state);
            respond::<UnitOk>(&tx, &id, Ok(UnitOk {})).await;
        }
        RequestKind::ReniceTask { task_id } => {
            respond(&tx, &id, handle_renice_task(&state, conn_id, &task_id)).await;
        }
        RequestKind::AdmitQueued { task_id } => {
            respond(&tx, &id, handle_admit_queued(&state, conn_id, &task_id)).await;
        }
        RequestKind::ReleaseAgent { child_id } => {
            let _ = child_id;
            respond::<UnitOk>(&tx, &id, Ok(UnitOk {})).await;
        }
        RequestKind::AgentSpawn {
            child_id,
            run_id,
            name,
            argv,
            cwd,
            env,
            session_file,
            conversation,
        } => match parent_session(&state, conn_id).and_then(|parent| {
            let conversation = crate::hosted::Conversation::parse(conversation.as_deref())?;
            Ok((parent, conversation))
        }) {
            Ok((parent, conversation)) => {
                let hosted = {
                    let st = state.lock().unwrap();
                    st.hosted.clone()
                };
                respond(
                    &tx,
                    &id,
                    hosted
                        .spawn(
                            &parent,
                            &child_id,
                            &run_id,
                            &name,
                            argv,
                            session_file,
                            cwd,
                            env,
                            conversation,
                        )
                        .await,
                )
                .await
            }
            Err(e) => respond(&tx, &id, Err::<serde_json::Value, _>(e)).await,
        },
        RequestKind::AgentInput {
            child_id,
            op,
            text,
            source,
            since,
            conversation,
        } => match authorize_agent(&state, conn_id, &child_id, true)
            .and_then(|()| crate::hosted::Conversation::parse(conversation.as_deref()))
        {
            Err(e) => respond(&tx, &id, Err::<serde_json::Value, _>(e)).await,
            Ok(conversation) => {
                let hosted = {
                    let st = state.lock().unwrap();
                    st.hosted.clone()
                };
                let source = if source.is_empty() {
                    "parent".into()
                } else {
                    source
                };
                respond(
                    &tx,
                    &id,
                    hosted
                        .rpc(
                            &child_id,
                            &op,
                            &text,
                            &source,
                            since.as_deref(),
                            conversation,
                        )
                        .await,
                )
                .await
            }
        },
        RequestKind::AgentWatch { child_id } => {
            let result = authorize_agent(&state, conn_id, &child_id, true).and_then(|()| {
                let st = state.lock().unwrap();
                st.hosted.watch(&child_id, conn_id).map(|()| UnitOk {})
            });
            respond(&tx, &id, result).await
        }
        RequestKind::AgentUnwatch { child_id } => {
            {
                let st = state.lock().unwrap();
                st.hosted.unwatch(&child_id, conn_id);
            }
            respond(&tx, &id, Ok::<_, ProtoError>(UnitOk {})).await
        }
        RequestKind::AgentComms {
            request_id,
            reason,
            message,
        } => {
            let (child_id, hosted) = {
                let st = state.lock().unwrap();
                (
                    st.conns
                        .get(&conn_id)
                        .and_then(|c| c.child_id.clone())
                        .unwrap_or_default(),
                    st.hosted.clone(),
                )
            };
            match hosted
                .comms(&child_id, &request_id, &reason, &message)
                .await
            {
                Ok(reply) => {
                    respond(
                        &tx,
                        &id,
                        Ok::<_, ProtoError>(serde_json::json!({ "reply": reply })),
                    )
                    .await
                }
                Err(e) => respond(&tx, &id, Err::<serde_json::Value, _>(e)).await,
            }
        }
        RequestKind::AgentCommsReply {
            request_id,
            child_id,
            message,
        } => {
            let result = authorize_agent(&state, conn_id, &child_id, false).and_then(|()| {
                let st = state.lock().unwrap();
                st.hosted
                    .comms_reply(&request_id, &child_id, &message)
                    .map(|()| UnitOk {})
            });
            respond(&tx, &id, result).await
        }
        RequestKind::AgentUiResponse {
            child_id,
            rpc_id,
            value,
            cancelled,
        } => {
            let result = authorize_agent(&state, conn_id, &child_id, false).and_then(|()| {
                let st = state.lock().unwrap();
                st.hosted
                    .ui_response(&child_id, &rpc_id, &value, cancelled)
                    .map(|()| UnitOk {})
            });
            respond(&tx, &id, result).await
        }
        RequestKind::HostedLookup {
            session_id,
            session_file,
        } => {
            let notice = {
                let st = state.lock().unwrap();
                st.hosted
                    .lookup(session_id.as_deref(), session_file.as_deref())
            };
            respond(
                &tx,
                &id,
                Ok::<_, ProtoError>(serde_json::json!({ "hosted": notice })),
            )
            .await
        }
        RequestKind::AgentCache {
            expires_at,
            tier,
            lifetime_ms,
        } => {
            {
                let st = state.lock().unwrap();
                let child_id = st
                    .conns
                    .get(&conn_id)
                    .and_then(|c| c.child_id.clone())
                    .unwrap_or_default();
                st.hosted.cache(&child_id, expires_at, tier, lifetime_ms);
            }
            respond(&tx, &id, Ok::<_, ProtoError>(UnitOk {})).await
        }
        RequestKind::AgentPark { child_id } => {
            let result = authorize_agent(&state, conn_id, &child_id, false).and_then(|()| {
                let st = state.lock().unwrap();
                st.hosted.park(&child_id, "interrupt").map(|()| UnitOk {})
            });
            respond(&tx, &id, result).await
        }
        RequestKind::AgentTakeover { child_id } => {
            match authorize_agent(&state, conn_id, &child_id, false) {
                Err(e) => respond(&tx, &id, Err::<UnitOk, _>(e)).await,
                Ok(()) => {
                    let hosted = {
                        let st = state.lock().unwrap();
                        st.hosted.clone()
                    };
                    respond(
                        &tx,
                        &id,
                        hosted.takeover(&child_id).await.map(|()| UnitOk {}),
                    )
                    .await
                }
            }
        }
        RequestKind::AgentPeers => {
            let (child_id, hosted, is_child) = {
                let st = state.lock().unwrap();
                let conn = st.conns.get(&conn_id);
                (
                    conn.and_then(|c| c.child_id.clone()).unwrap_or_default(),
                    st.hosted.clone(),
                    conn.is_some_and(|c| c.role == ConnRole::Child),
                )
            };
            if !is_child {
                respond(
                    &tx,
                    &id,
                    Err::<serde_json::Value, _>(ProtoError::new(
                        E_FORBIDDEN,
                        "agent_peers is for a hosted child",
                    )),
                )
                .await;
            } else {
                respond(
                    &tx,
                    &id,
                    Ok::<_, ProtoError>(serde_json::json!({ "peers": hosted.peers(&child_id) })),
                )
                .await;
            }
        }
        RequestKind::Supervise {} => {
            respond(&tx, &id, handle_supervise(&state, conn_id).await).await;
        }
        RequestKind::Intercom { .. } => {
            // Intercepted in the connection's read loop so a connection's
            // ops serialize in wire order; reaching dispatch means the
            // enqueue failed before the loop could answer.
            respond::<UnitOk>(
                &tx,
                &id,
                Err(ProtoError::new(E_INTERNAL, "intercom op was not queued")),
            )
            .await;
        }
        RequestKind::MessagingReconnect => {
            respond(&tx, &id, handle_messaging_reconnect(&state)).await
        }
        RequestKind::ReloadMessaging => {
            respond(&tx, &id, handle_reload_messaging(&state).await).await
        }
        RequestKind::NetworkStatus => respond(&tx, &id, handle_network_status(&state).await).await,
        RequestKind::MeshTransferRoot { target } => {
            respond(&tx, &id, handle_mesh_transfer_root(&state, &target).await).await
        }
        RequestKind::Shutdown => respond(&tx, &id, handle_shutdown(&state, conn_id)).await,
        RequestKind::Upgrade => respond(&tx, &id, handle_upgrade(&state, conn_id)).await,
        #[cfg(feature = "test-clock")]
        ref k @ (RequestKind::ClockStatus | RequestKind::ClockAdvance { .. }) => {
            respond(&tx, &id, handle_clock(&state, k).await).await
        }
        #[cfg(feature = "test-clock")]
        RequestKind::DebugCrash => std::process::exit(101),
    }
}

/// Test-only: exit once the test process named by `PI_FAMULUS_TEST_OWNER` is gone.
/// A manual-clock daemon never idles out on its own (only the test advances
/// its timers), so one left by a killed test binary would otherwise run, and
/// hold its tasks, forever. Exiting without a shutdown is a crash: every
/// runner's lifeline breaks and takes its group down. Polls in real time.
#[cfg(feature = "test-clock")]
fn spawn_test_owner_watch(home: &std::path::Path) {
    let Some(owner) = std::env::var("PI_FAMULUS_TEST_OWNER")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
    else {
        return;
    };
    let home = home.to_path_buf();
    std::thread::spawn(move || {
        while crate::sys::pid_alive(owner) {
            std::thread::sleep(Duration::from_millis(200));
        }
        lifecycle::log_line(&home, &format!("test owner {owner} is gone; exiting"));
        std::process::exit(1);
    });
}

/// Test-only: inspect or advance the manual clock (`test-clock` feature).
#[cfg(feature = "test-clock")]
async fn handle_clock(
    state: &Shared,
    req: &RequestKind,
) -> Result<crate::clock::ClockStatus, ProtoError> {
    let clock = state.lock().unwrap().clock.clone();
    let Some(m) = clock.manual() else {
        return Err(ProtoError::new(
            E_BAD_REQUEST,
            "manual clock not enabled (start the daemon with PI_FAMULUS_TEST_CLOCK=manual)",
        ));
    };
    let mut status = match req {
        RequestKind::ClockAdvance { ms } => {
            let status = m.advance(*ms);
            if let Some(rt) = current_intercom_rt(state) {
                rt.collect_ingress_for_test_clock()
                    .await
                    .map_err(|message| ProtoError::new(E_INTERNAL, message))?;
            }
            status
        }
        _ => m.status(),
    };
    status.dropped_oversized_frames = OVERSIZED_DROPPED.load(std::sync::atomic::Ordering::SeqCst);
    {
        let st = state.lock().unwrap();
        status.pending_agents = st.load_queue.len() as u64;
        status.live_fanouts = st
            .registry
            .tasks
            .values()
            .filter(|e| e.fanout.as_ref().is_some_and(|h| !h.is_finished()))
            .count() as u64;
    }
    status.accepted_connections = ACCEPTED_CONNECTIONS.load(std::sync::atomic::Ordering::SeqCst);
    Ok(status)
}

fn authorize_agent(
    state: &Shared,
    conn_id: u64,
    child_id: &str,
    sibling_input: bool,
) -> Result<(), ProtoError> {
    let st = state.lock().unwrap();
    let conn = st
        .conns
        .get(&conn_id)
        .ok_or_else(|| ProtoError::new(E_INTERNAL, "connection gone"))?;
    let role = match conn.role {
        ConnRole::Cli => "cli",
        ConnRole::Child => "child",
        ConnRole::Parent => "parent",
    };
    let session = conn.session_id.clone();
    let caller = conn.child_id.clone();
    st.hosted.authorize(
        role,
        session.as_deref(),
        caller.as_deref(),
        child_id,
        sibling_input,
    )
}

fn parent_session(state: &Shared, conn_id: u64) -> Result<String, ProtoError> {
    let st = state.lock().unwrap();
    let conn = st
        .conns
        .get(&conn_id)
        .ok_or_else(|| ProtoError::new(E_INTERNAL, "connection gone"))?;
    if conn.role == ConnRole::Child {
        return Err(ProtoError::new(
            E_FORBIDDEN,
            "a hosted child cannot spawn subagents",
        ));
    }
    conn.session_id.clone().ok_or_else(|| {
        ProtoError::new(
            E_SESSION_REQUIRED,
            "agent_spawn requires an extension session",
        )
    })
}

async fn respond<T: Serialize>(tx: &OutTx, id: &str, result: Result<T, ProtoError>) {
    let mut frame = match result {
        Ok(body) => encode_ok(id, &body),
        Err(e) => encode_error(id, &e.code, &e.message),
    };
    // Every request gets an answer: a response that does not fit a frame
    // becomes an error instead of silently disappearing.
    if frame.bytes.len() > MAX_FRAME_SIZE as usize {
        frame = encode_error(id, E_INTERNAL, "response exceeds the 4 MiB frame limit");
    }
    #[cfg(debug_assertions)]
    mark_test_writer_queue_full(tx, id);
    let _ = tx.send(frame).await;
}

#[cfg(debug_assertions)]
fn mark_test_writer_queue_full(tx: &OutTx, id: &str) {
    if !id.starts_with("p16-status-") || tx.capacity() != 0 {
        return;
    }
    if let Some(marker) = std::env::var_os("PI_FAMULUS_TEST_WRITER_QUEUE_FULL_MARKER") {
        let _ = std::fs::write(marker, b"full");
    }
}

fn encode_ok<T: Serialize>(id: &str, body: &T) -> OutFrame {
    OutFrame::plain(Arc::new(encode(&Response {
        v: PROTO_VERSION,
        id: id.to_string(),
        ok: true,
        body,
    })))
}

fn encode_error(id: &str, code: &str, message: &str) -> OutFrame {
    OutFrame::plain(Arc::new(encode(&Response {
        v: PROTO_VERSION,
        id: id.to_string(),
        ok: false,
        body: ErrorBody {
            error: ProtoError::new(code, message),
        },
    })))
}

fn encode_event(kind: &EventKind) -> OutFrame {
    OutFrame::plain(encode_event_bytes(kind))
}

/// [`Event`] over a borrowed kind: an event can hold a large tree.
#[derive(Serialize)]
struct EventFrame<'a> {
    v: u32,
    #[serde(rename = "type")]
    msg_type: &'static str,
    #[serde(flatten)]
    kind: &'a EventKind,
}

/// Serialise an event as it is, but for an `output` too large for a frame:
/// that one goes without its `monitor_records`, saying how many, and the
/// client frames the lines from the chunk.
fn encode_event_bytes(kind: &EventKind) -> Arc<Vec<u8>> {
    let encoded = |kind| {
        encode(&EventFrame {
            v: PROTO_VERSION,
            msg_type: "event",
            kind,
        })
    };
    let bytes = encoded(kind);
    match kind {
        EventKind::Output {
            task_id,
            chunk,
            next_cursor,
            monitor_records: Some(records),
            ..
        } if bytes.len() > MAX_FRAME_SIZE as usize => Arc::new(encoded(&EventKind::Output {
            task_id: task_id.clone(),
            chunk: chunk.clone(),
            next_cursor: *next_cursor,
            monitor_records: None,
            monitor_records_dropped: Some(records.len() as u64),
        })),
        _ => Arc::new(bytes),
    }
}

fn access_for(st: &DaemonState, conn_id: u64) -> Result<Access, ProtoError> {
    let h = st
        .conns
        .get(&conn_id)
        .ok_or_else(|| ProtoError::new(E_INTERNAL, "connection gone"))?;
    match h.kind {
        ClientKind::Extension => match &h.session_id {
            Some(sid) => Ok(Access::Extension(sid.clone())),
            None => Err(ProtoError::new(
                E_SESSION_REQUIRED,
                "extension connection has no session",
            )),
        },
        ClientKind::Cli => Ok(Access::Cli),
    }
}

fn send_event_to_session(state: &Shared, session_id: &str, kind: EventKind) {
    let tx = {
        let st = state.lock().unwrap();
        st.sessions
            .get(session_id)
            .and_then(|s| s.conn_id)
            .and_then(|cid| st.conns.get(&cid))
            .map(|h| h.tx.clone())
    };
    if let Some(tx) = tx {
        let _ = tx.try_send(encode_bounded_event(&kind));
    }
}

// ---------------------------------------------------------------------------
// Message handlers
// ---------------------------------------------------------------------------

pub struct StartSpec {
    pub kind: TaskKind,
    pub command: String,
    pub cwd: Option<String>,
    pub env: HashMap<String, String>,
    pub timeout_ms: Option<u64>,
    pub origin: Option<Origin>,
    pub key: Option<String>,
    pub label: Option<String>,
    pub shell: Option<ShellSpec>,
    pub script_lease: Option<String>,
}

/// A client label is display text: one line, no control or bidi formatting
/// characters, and no longer than a clipped command, so it cannot break,
/// reorder, or spoof a row, or bloat records.
fn clean_label(raw: &str) -> Option<String> {
    let bidi = |c: char| matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
    let line: String = raw
        .chars()
        .map(|c| if c.is_control() || bidi(c) { ' ' } else { c })
        .collect();
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    (!line.is_empty()).then(|| crate::events::clip_chars(&line, crate::events::COMMAND_CHARS))
}

fn is_lease_revoked(st: &DaemonState, session_id: &str, lease: Option<&str>) -> bool {
    let Some(lease_id) = lease else { return false };
    st.revoked_leases
        .contains(&(session_id.to_string(), lease_id.to_string()))
}

fn record_revoked_lease(st: &mut DaemonState, session_id: &str, lease_id: &str) {
    let key = (session_id.to_string(), lease_id.to_string());
    if st.revoked_leases.insert(key.clone()) {
        st.revoked_lease_order.push_back(key);
        while st.revoked_lease_order.len() > REVOKED_LEASES_MAX {
            if let Some(old) = st.revoked_lease_order.pop_front() {
                st.revoked_leases.remove(&old);
            }
        }
    }
}

fn handle_start(state: &Shared, conn_id: u64, spec: StartSpec) -> Result<StartOk, ProtoError> {
    let StartSpec {
        kind,
        command,
        cwd,
        env,
        timeout_ms,
        origin,
        key,
        label,
        shell,
        script_lease,
    } = spec;
    if let Some(ref s) = shell {
        if s.path.trim().is_empty() {
            return Err(ProtoError::new(E_BAD_REQUEST, "empty shell path"));
        }
    }
    let label = label.as_deref().and_then(clean_label);
    let (session_id, home) = {
        let st = state.lock().unwrap();
        if st.shutdown {
            return Err(ProtoError::new(E_INTERNAL, SHUTTING_DOWN));
        }
        let h = st
            .conns
            .get(&conn_id)
            .ok_or_else(|| ProtoError::new(E_INTERNAL, "connection gone"))?;
        // §3.3: session_id comes from the connection binding.
        let sid = match &h.session_id {
            Some(s) => s.clone(),
            None => {
                return Err(ProtoError::new(
                    E_SESSION_REQUIRED,
                    "start requires an extension session",
                ))
            }
        };
        if is_lease_revoked(&st, &sid, script_lease.as_deref()) {
            return Err(ProtoError::new(E_BAD_REQUEST, "script lease revoked"));
        }
        (sid, st.home.clone())
    };
    // A resent start (same session, same key) gets the task it started.
    if let Some(k) = &key {
        let st = state.lock().unwrap();
        let want = format!("{session_id}\u{0}{k}");
        let prior = st
            .start_keys
            .iter()
            .rev()
            .find(|(sk, _)| *sk == want)
            .map(|(_, t)| t.clone());
        if let Some(tid) = prior {
            if let Some(e) = st.registry.tasks.get(&tid) {
                return Ok(StartOk {
                    task_id: tid,
                    pid: e.record.pid,
                    queued: e.record.queued,
                    nice: e.record.nice,
                });
            }
        }
    }
    if command.trim().is_empty() {
        return Err(ProtoError::new(E_BAD_REQUEST, "empty command"));
    }
    let cwd = cwd.unwrap_or_else(|| {
        std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "/".into())
    });

    let (task_id, out_path) = {
        let st = state.lock().unwrap();
        let id = st.registry.generate_task_id(kind, &session_id);
        let path = registry::task_output_path(&home, &session_id, &id);
        (id, path)
    };
    if let Some(parent) = out_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    remember_start_key(state, &session_id, key.as_deref(), &task_id);
    let queued = QueuedShell {
        task_id: task_id.clone(),
        session_id: session_id.clone(),
        conn_id,
        kind,
        command: command.clone(),
        cwd: cwd.clone(),
        env: env.clone(),
        timeout_ms,
        origin: origin.clone(),
        key: key.clone(),
        label: label.clone(),
        shell,
        script_lease,
        out_path: out_path.clone(),
        queued_at_ms: now_ms(),
    };
    match load_decision(state, kind, &command) {
        crate::load::Admit::Queue => {
            maybe_auto_renice(state);
            escalate_running_shells_nice(state);
            enqueue_shell(state, queued)?;
            Ok(StartOk {
                task_id,
                pid: 0,
                queued: true,
                nice: 0,
            })
        }
        crate::load::Admit::Run { nice } => {
            maybe_auto_renice(state);
            spawn_queued_shell(state, queued, nice)
        }
    }
}

fn remember_start_key(state: &Shared, session_id: &str, key: Option<&str>, task_id: &str) {
    let Some(k) = key else { return };
    let mut st = state.lock().unwrap();
    st.start_keys
        .push_back((format!("{session_id}\u{0}{k}"), task_id.to_string()));
    while st.start_keys.len() > START_KEYS_MAX {
        st.start_keys.pop_front();
    }
}

fn running_managed_shell_samples(st: &DaemonState) -> Vec<crate::load::ManagedShellSample> {
    st.registry
        .tasks
        .values()
        .filter(|e| {
            e.record.kind == TaskKind::Shell
                && e.record.status == TaskStatus::Running
                && !e.record.queued
                && e.record.pid != 0
        })
        .map(|e| crate::load::ManagedShellSample {
            started_at: e.record.started_at,
            live_cpu_percent: e.record.live_cpu_percent,
            live_cpu_stale: e.record.live_cpu_stale,
            lightweight: crate::workkind::is_lightweight_shell(&e.record.command),
        })
        .collect()
}

fn load_snapshot_locked(
    st: &DaemonState,
) -> (
    crate::load::LoadSnapshot,
    f64,
    Option<f64>,
    crate::load::MaxLoadSetting,
    usize,
) {
    let now = now_ms();
    let (setting, policy) = crate::load::load_config(&st.home);
    let ncpu = crate::load::ncpu();
    let pinned_host = crate::load::test_load_pinned();
    let load_1m = crate::load::loadavg_1m();
    let host_cpu_load = if pinned_host.is_some() {
        None
    } else {
        st.host_cpu_cores
    };
    let host_load = pinned_host
        .unwrap_or_else(|| crate::load::calibrated_host_load(load_1m, host_cpu_load, ncpu));
    let samples = running_managed_shell_samples(st);
    // Hermetic tests pin PI_FAMULUS_TEST_LOAD=0 to signal an idle host without
    // letting bursts of rapid test shells trip startup virtual load.
    let suppress_virtual =
        pinned_host == Some(0.0) && crate::load::test_managed_load_pinned().is_none();
    let managed = crate::load::compute_managed_load(&samples, now, suppress_virtual);
    let snapshot = crate::load::LoadSnapshot {
        policy,
        host_load,
        managed_load: managed.total(),
        virtual_load: managed.virtual_cores,
        max_load: setting.effective(ncpu),
        running_managed_shells: samples.len(),
        host_pinned: pinned_host.is_some(),
    };
    (snapshot, load_1m, host_cpu_load, setting, ncpu)
}

fn load_decision(state: &Shared, kind: TaskKind, command: &str) -> crate::load::Admit {
    let st = state.lock().unwrap();
    let (snapshot, _, _, _, _) = load_snapshot_locked(&st);
    let is_monitor = kind == TaskKind::Monitor;
    let is_lightweight = !is_monitor && crate::workkind::is_lightweight_shell(command);
    snapshot.admit(is_monitor, is_lightweight)
}

fn load_status_locked(st: &DaemonState) -> LoadSchedulerStatus {
    let (snapshot, load_1m, host_cpu_load, setting, ncpu) = load_snapshot_locked(st);
    let queued = st.load_queue.len();
    let reniced = st
        .registry
        .tasks
        .values()
        .filter(|e| e.record.status == TaskStatus::Running && e.record.nice > 0)
        .count();
    LoadSchedulerStatus {
        load_1m,
        host_cpu_load,
        managed_load: snapshot.managed_load,
        virtual_load: snapshot.virtual_load,
        effective_load: snapshot.effective_load(),
        policy: snapshot.policy.display(),
        max_load: snapshot.max_load,
        max_load_configured: setting.display(),
        ncpu,
        running_shells: snapshot.running_managed_shells,
        queued_shells: queued,
        reniced_shells: reniced,
    }
}

fn enqueue_shell(state: &Shared, q: QueuedShell) -> Result<(), ProtoError> {
    let now = now_ms();
    let home = {
        let st = state.lock().unwrap();
        if st.load_queue.len() >= LOAD_QUEUE_MAX {
            return Err(ProtoError::new(
                E_INTERNAL,
                format!("load queue full ({LOAD_QUEUE_MAX} shells queued)"),
            ));
        }
        st.home.clone()
    };
    let (out_file, _) = task::open_output_files(&q.out_path)
        .map_err(|e| ProtoError::new(E_INTERNAL, format!("open output: {e}")))?;
    let output = Arc::new(Mutex::new(task::OutputState::new(Some(out_file), 0)));
    let record_command =
        crate::proto::truncate_utf8_bytes(&q.command, crate::proto::MAX_RECORD_COMMAND_BYTES);
    let record = TaskRecord {
        task_id: q.task_id.clone(),
        session_id: q.session_id.clone(),
        kind: q.kind,
        command: record_command,
        cwd: q.cwd.clone(),
        pid: 0,
        status: TaskStatus::Running,
        exit_code: None,
        signal: None,
        started_at: now,
        ended_at: None,
        output_path: q.out_path.to_string_lossy().into_owned(),
        output_size: 0,
        origin: q.origin.clone(),
        backgrounded_at: None,
        end_reason: None,
        cpu_user_ms: None,
        cpu_sys_ms: None,
        max_rss_kb: None,
        live_cpu_user_ms: None,
        live_cpu_sys_ms: None,
        live_cpu_percent: None,
        live_cpu_sampled_at: None,
        live_cpu_stale: false,
        live_rss_kb: None,
        label: q.label.clone(),
        nice: 0,
        queued: true,
        queue_ms: None,
        script_lease: q.script_lease.clone(),
    };
    registry::persist_record(&home, &record)
        .map_err(|e| ProtoError::new(E_INTERNAL, format!("persist failed: {e}")))?;
    {
        let mut st = state.lock().unwrap();
        if is_lease_revoked(&st, &q.session_id, q.script_lease.as_deref()) {
            return Err(ProtoError::new(E_BAD_REQUEST, "script lease revoked"));
        }
        crate::events::emit(
            &home,
            Some(&q.session_id),
            "task.queued",
            Some(&q.task_id),
            serde_json::json!({"kind": q.kind, "reason": "load"}),
        );
        let entry = TaskEntry::new_queued(record, output);
        st.registry.tasks.insert(q.task_id.clone(), entry);
        st.load_queue.push_back(q);
        st.load_notify.notify_one();
    }
    Ok(())
}

fn spawn_queued_shell(state: &Shared, q: QueuedShell, nice: i32) -> Result<StartOk, ProtoError> {
    let home = {
        let st = state.lock().unwrap();
        if is_lease_revoked(&st, &q.session_id, q.script_lease.as_deref()) {
            return Err(ProtoError::new(E_BAD_REQUEST, "script lease revoked"));
        }
        st.home.clone()
    };
    let (out_file, _) = task::open_output_files(&q.out_path)
        .map_err(|e| ProtoError::new(E_INTERNAL, format!("open output: {e}")))?;
    let parts = task::spawn_process_with_shell(&q.command, &q.cwd, &q.env, q.shell.as_ref())
        .map_err(|e| ProtoError::new(E_INTERNAL, format!("spawn failed: {e}")))?;
    let pid = parts.pid;
    if nice != 0 {
        let _ = crate::sys::set_group_nice(pid, nice);
    }
    let output = Arc::new(Mutex::new(task::OutputState::new(Some(out_file), 0)));
    let now = now_ms();
    let queue_ms = Some(now.saturating_sub(q.queued_at_ms));
    let record_command =
        crate::proto::truncate_utf8_bytes(&q.command, crate::proto::MAX_RECORD_COMMAND_BYTES);
    let record = TaskRecord {
        task_id: q.task_id.clone(),
        session_id: q.session_id.clone(),
        kind: q.kind,
        command: record_command.clone(),
        cwd: q.cwd.clone(),
        pid,
        status: TaskStatus::Running,
        exit_code: None,
        signal: None,
        started_at: now,
        ended_at: None,
        output_path: q.out_path.to_string_lossy().into_owned(),
        output_size: 0,
        origin: q.origin.clone(),
        backgrounded_at: None,
        end_reason: None,
        cpu_user_ms: None,
        cpu_sys_ms: None,
        max_rss_kb: None,
        live_cpu_user_ms: None,
        live_cpu_sys_ms: None,
        live_cpu_percent: None,
        live_cpu_sampled_at: None,
        live_cpu_stale: false,
        live_rss_kb: None,
        label: q.label.clone(),
        nice,
        queued: false,
        queue_ms,
        script_lease: q.script_lease.clone(),
    };
    if let Err(e) = registry::persist_record(&home, &record) {
        let _ = task::signal_group(pid, task::SIGKILL);
        #[cfg(windows)]
        crate::sys::drop_job(pid, parts.job_generation);
        return Err(ProtoError::new(E_INTERNAL, format!("persist failed: {e}")));
    }
    {
        let mut st = state.lock().unwrap();
        if is_lease_revoked(&st, &q.session_id, q.script_lease.as_deref()) {
            // Lease was revoked while spawning: kill the new process group immediately
            // so late arrivals never escape revocation.
            let _ = task::signal_group(pid, task::SIGKILL);
            #[cfg(windows)]
            crate::sys::drop_job(pid, parts.job_generation);
            let mut killed = record;
            killed.status = TaskStatus::Killed;
            killed.ended_at = Some(now_ms());
            killed.end_reason = Some("stopped:script-lease".into());
            let _ = registry::persist_record(&home, &killed);
            if let Some(existing) = st.registry.tasks.get_mut(&q.task_id) {
                existing.record = killed;
                existing.record.queued = false;
                let _ = existing.status_tx.send(TaskStatus::Killed);
            }
            crate::events::emit(
                &home,
                Some(&q.session_id),
                "task.exit",
                Some(&q.task_id),
                serde_json::json!({"status": "killed", "end_reason": "stopped:script-lease"}),
            );
            return Err(ProtoError::new(E_BAD_REQUEST, "script lease revoked"));
        }
        crate::events::emit(
            &home,
            Some(&q.session_id),
            "task.start",
            Some(&q.task_id),
            serde_json::json!({
                "kind": q.kind,
                "command": crate::events::clip_chars(&q.command, crate::events::COMMAND_CHARS),
                "origin": q.origin.clone(),
                "pid": pid,
                "label": q.label,
                "nice": nice,
            }),
        );
        let mut entry = TaskEntry::new_running(record, parts, output, q.timeout_ms);
        // Admission starts the process, not a new task. Keep the channel
        // that foreground waiters subscribed to while the shell was queued.
        if let Some(queued) = st.registry.tasks.get(&q.task_id) {
            entry.status_tx = queued.status_tx.clone();
        }
        if q.kind == TaskKind::Monitor {
            entry.watchers.insert(q.conn_id);
            if let Some(h) = st.conns.get(&q.conn_id) {
                h.written.lock().unwrap().insert(q.task_id.clone(), 0);
            }
        }
        st.registry.tasks.insert(q.task_id.clone(), entry);
    }
    start_task_io(state, &q.task_id);
    spawn_exit_watch(state, &q.task_id);
    #[cfg(windows)]
    if crate::sys::task_shell().kind == crate::sys::ShellKind::Posix {
        tokio::spawn(watch_shell_start(state.clone(), q.task_id.clone(), pid));
    }
    send_event_to_session(
        state,
        &q.session_id,
        EventKind::TaskStarted {
            task_id: q.task_id.clone(),
            kind: q.kind,
            command: record_command,
            pid,
            ts: now,
            origin: q.origin.clone(),
        },
    );
    Ok(StartOk {
        task_id: q.task_id,
        pid,
        queued: false,
        nice,
    })
}

fn drain_load_queue(state: &Shared) {
    maybe_auto_renice(state);
    loop {
        let next = {
            let mut st = state.lock().unwrap();
            if st.load_queue.is_empty() {
                None
            } else {
                Some(st.load_queue.pop_front().unwrap())
            }
        };
        let Some(q) = next else { return };
        {
            let mut st = state.lock().unwrap();
            if is_lease_revoked(&st, &q.session_id, q.script_lease.as_deref()) {
                let home = st.home.clone();
                if let Some(e) = st.registry.tasks.get_mut(&q.task_id) {
                    if e.record.queued {
                        e.record.queued = false;
                        e.record.status = TaskStatus::Killed;
                        e.record.ended_at = Some(now_ms());
                        e.record.end_reason = Some("stopped:script-lease".into());
                        e.output.lock().unwrap().file.take();
                        let _ = e.status_tx.send(TaskStatus::Killed);
                        let _ = registry::persist_record(&home, &e.record);
                    }
                }
                continue;
            }
        }
        match load_decision(state, q.kind, &q.command) {
            crate::load::Admit::Queue => {
                let mut st = state.lock().unwrap();
                st.load_queue.push_front(q);
                return;
            }
            crate::load::Admit::Run { nice } => {
                let id = q.task_id.clone();
                let session = q.session_id.clone();
                if let Err(e) = spawn_queued_shell(state, q, nice) {
                    lifecycle::log_line(
                        &state.lock().unwrap().home,
                        &format!("load queue spawn failed: {}", e.message),
                    );
                    fail_queued_shell(state, &id, &session, &e.message);
                }
            }
        }
    }
}

/// When host load is elevated, drop already-running shells to nice 10.
fn event_end_reason(event: &EventKind) -> Option<String> {
    match event {
        EventKind::TaskExited { end_reason, .. } => end_reason.clone(),
        _ => None,
    }
}

fn queued_exit_event(state: &Shared, task_id: &str) -> Option<EventKind> {
    let st = state.lock().unwrap();
    let e = st.registry.tasks.get(task_id)?;
    let now = now_ms();
    Some(EventKind::TaskExited {
        task_id: task_id.to_string(),
        exit_code: e.record.exit_code,
        signal: e.record.signal.clone(),
        duration_ms: now.saturating_sub(e.record.started_at),
        output_path: e.record.output_path.clone(),
        output_size: e.record.output_size,
        ts: now,
        end_reason: e.record.end_reason.clone(),
    })
}

fn finalize_queued_shells_for_session(st: &mut DaemonState, sid: &str, end_reason: &str) {
    let queued_ids: Vec<String> = st
        .load_queue
        .iter()
        .filter(|q| q.session_id == sid)
        .map(|q| q.task_id.clone())
        .collect();
    st.load_queue.retain(|q| q.session_id != sid);
    let now = now_ms();
    let home = st.home.clone();
    for tid in queued_ids {
        let Some(e) = st.registry.tasks.get_mut(&tid) else {
            continue;
        };
        if !e.record.queued {
            continue;
        }
        e.record.queued = false;
        e.record.status = TaskStatus::Killed;
        e.record.ended_at = Some(now);
        e.record.end_reason = Some(end_reason.into());
        e.output.lock().unwrap().file.take();
        let _ = e.status_tx.send(TaskStatus::Killed);
        let _ = registry::persist_record(&home, &e.record);
        crate::events::emit(
            &home,
            Some(sid),
            "task.exit",
            Some(&tid),
            serde_json::json!({"status": "killed", "end_reason": end_reason}),
        );
    }
}

fn maybe_auto_renice(state: &Shared) {
    let (home, targets) = {
        let st = state.lock().unwrap();
        let (snapshot, _, _, _, _) = load_snapshot_locked(&st);
        if !snapshot.is_elevated() {
            return;
        }
        let home = st.home.clone();
        let targets: Vec<(String, u32)> = st
            .registry
            .tasks
            .values()
            .filter(|e| {
                e.record.kind == TaskKind::Shell
                    && e.record.status == TaskStatus::Running
                    && !e.record.queued
                    && e.record.pid != 0
                    && e.record.nice < crate::load::ELEVATED_NICE
            })
            .map(|e| (e.record.task_id.clone(), e.record.pid))
            .collect();
        (home, targets)
    };
    for (task_id, pid) in targets {
        if crate::sys::set_group_nice(pid, crate::load::ELEVATED_NICE).is_err() {
            continue;
        }
        let mut st = state.lock().unwrap();
        if let Some(e) = st.registry.tasks.get_mut(&task_id) {
            e.record.nice = crate::load::ELEVATED_NICE;
            let _ = registry::persist_record(&home, &e.record);
        }
    }
}

/// When load pressure actually forces a shell to queue, push already-running
/// non-lightweight shells down to [`crate::load::LOWEST_NICE`] (19) so CPU-hungry
/// background tasks yield first.
fn escalate_running_shells_nice(state: &Shared) {
    let (home, targets) = {
        let st = state.lock().unwrap();
        let home = st.home.clone();
        let targets: Vec<(String, u32)> = st
            .registry
            .tasks
            .values()
            .filter(|e| {
                e.record.kind == TaskKind::Shell
                    && e.record.status == TaskStatus::Running
                    && !e.record.queued
                    && e.record.pid != 0
                    && e.record.nice < crate::load::LOWEST_NICE
                    && !crate::workkind::is_lightweight_shell(&e.record.command)
            })
            .map(|e| (e.record.task_id.clone(), e.record.pid))
            .collect();
        (home, targets)
    };
    for (task_id, pid) in targets {
        if crate::sys::set_group_nice(pid, crate::load::LOWEST_NICE).is_err() {
            continue;
        }
        let mut st = state.lock().unwrap();
        if let Some(e) = st.registry.tasks.get_mut(&task_id) {
            e.record.nice = crate::load::LOWEST_NICE;
            let _ = registry::persist_record(&home, &e.record);
        }
    }
}

fn fail_queued_shell(state: &Shared, task_id: &str, session_id: &str, error: &str) {
    let now = now_ms();
    let (home, event, output_path, output_size) = {
        let mut st = state.lock().unwrap();
        let home = st.home.clone();
        let Some(e) = st.registry.tasks.get_mut(task_id) else {
            return;
        };
        e.record.queued = false;
        e.record.status = TaskStatus::Failed;
        e.record.ended_at = Some(now);
        e.record.end_reason = Some("spawn-failed".into());
        e.output.lock().unwrap().file.take();
        let _ = e.status_tx.send(TaskStatus::Failed);
        let _ = registry::persist_record(&home, &e.record);
        crate::events::emit(
            &home,
            Some(session_id),
            "task.exit",
            Some(task_id),
            serde_json::json!({"status": "failed", "error": error, "end_reason": "spawn-failed"}),
        );
        let event = EventKind::TaskExited {
            task_id: task_id.to_string(),
            exit_code: None,
            signal: None,
            duration_ms: now.saturating_sub(e.record.started_at),
            output_path: e.record.output_path.clone(),
            output_size: e.record.output_size,
            ts: now,
            end_reason: e.record.end_reason.clone(),
        };
        (
            home,
            event,
            e.record.output_path.clone(),
            e.record.output_size,
        )
    };
    let _ = (home, output_path, output_size);
    send_event_to_session(state, session_id, event);
}

fn handle_renice_task(state: &Shared, conn_id: u64, task_id: &str) -> Result<UnitOk, ProtoError> {
    let mut st = state.lock().unwrap();
    let acc = access_for(&st, conn_id)?;
    let e = st.registry.visible_mut(task_id, &acc)?;
    if e.record.status != TaskStatus::Running || e.record.queued || e.record.pid == 0 {
        return Err(ProtoError::new(
            E_BAD_REQUEST,
            "task is not a running shell",
        ));
    }
    let next = crate::load::next_nice(e.record.nice);
    let pid = e.record.pid;
    let home = st.home.clone();
    drop(st);
    crate::sys::set_group_nice(pid, next)
        .map_err(|e| ProtoError::new(E_INTERNAL, e.to_string()))?;
    let mut st = state.lock().unwrap();
    if let Some(e) = st.registry.tasks.get_mut(task_id) {
        e.record.nice = next;
        let _ = registry::persist_record(&home, &e.record);
    }
    Ok(UnitOk {})
}

fn handle_admit_queued(state: &Shared, conn_id: u64, task_id: &str) -> Result<UnitOk, ProtoError> {
    let q = {
        let mut st = state.lock().unwrap();
        let acc = access_for(&st, conn_id)?;
        let e = st.registry.visible(task_id, &acc)?;
        if !e.record.queued {
            return Err(ProtoError::new(E_BAD_REQUEST, "task is not load-queued"));
        }
        let idx = st
            .load_queue
            .iter()
            .position(|q| q.task_id == task_id)
            .ok_or_else(|| ProtoError::new(E_NOT_FOUND, "queued task missing"))?;
        st.load_queue.remove(idx)
    };
    let Some(q) = q else {
        return Err(ProtoError::new(E_NOT_FOUND, "queued task missing"));
    };
    spawn_queued_shell(state, q, crate::load::DEFAULT_NICE)?;
    Ok(UnitOk {})
}

fn spawn_load_scheduler(state: &Shared) {
    let notify = state.lock().unwrap().load_notify.clone();
    let state = state.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = notify.notified() => {}
                _ = tokio::time::sleep(LOAD_TICK) => {}
            }
            drain_load_queue(&state);
        }
    });
}

async fn handle_wait(
    state: &Shared,
    conn_id: u64,
    task_id: &str,
    budget_ms: u64,
) -> Result<WaitOk, ProtoError> {
    // A watch notification (including channel closure) is only a reason to
    // recheck the registry. Subscribe under the same lock as the status read
    // so we cannot miss an exit, and keep one deadline across rechecks.
    let deadline = tokio::time::sleep(Duration::from_millis(budget_ms));
    tokio::pin!(deadline);
    loop {
        let mut rx = {
            let st = state.lock().unwrap();
            let acc = access_for(&st, conn_id)?;
            let e = st.registry.visible(task_id, &acc)?;
            if e.record.status.is_terminal() {
                return Ok(WaitOk {
                    done: true,
                    exit_code: e.record.exit_code,
                    queued: false,
                    queue_ms: e.record.queue_ms,
                });
            }
            e.status_tx.subscribe()
        };
        tokio::select! {
            biased;
            _ = rx.changed() => {}
            _ = &mut deadline => {
                enum DeadlineOutcome {
                    Ready(WaitOk),
                    AwaitTimeoutKill(tokio::sync::watch::Receiver<TaskStatus>),
                }
                let outcome = {
                    let st = state.lock().unwrap();
                    match st.registry.tasks.get(task_id) {
                        Some(e) if e.record.status.is_terminal() => DeadlineOutcome::Ready(WaitOk {
                            done: true,
                            exit_code: e.record.exit_code,
                            queued: false,
                            queue_ms: e.record.queue_ms,
                        }),
                        Some(e) if e.record.queued => DeadlineOutcome::Ready(WaitOk {
                            done: false,
                            exit_code: None,
                            queued: true,
                            queue_ms: Some(now_ms().saturating_sub(e.record.started_at)),
                        }),
                        Some(e)
                            if e.timed_out
                                || e.timeout_deadline_ms
                                    .is_some_and(|d| d <= now_ms().saturating_add(50)) =>
                        {
                            DeadlineOutcome::AwaitTimeoutKill(e.status_tx.subscribe())
                        }
                        Some(e) => DeadlineOutcome::Ready(WaitOk {
                            done: false,
                            exit_code: None,
                            queued: false,
                            queue_ms: e.record.queue_ms,
                        }),
                        None => DeadlineOutcome::Ready(WaitOk {
                            done: false,
                            exit_code: None,
                            queued: false,
                            queue_ms: None,
                        }),
                    }
                };
                match outcome {
                    DeadlineOutcome::Ready(ok) => return Ok(ok),
                    DeadlineOutcome::AwaitTimeoutKill(mut kill_rx) => {
                        // A hard timeout kill is already firing or within 50ms of
                        // firing: wait briefly so we return done:true instead of a
                        // false "continues in the background" receipt.
                        let grace = tokio::time::sleep(Duration::from_millis(1_500));
                        tokio::pin!(grace);
                        loop {
                            {
                                let st = state.lock().unwrap();
                                match st.registry.tasks.get(task_id) {
                                    Some(e) if e.record.status.is_terminal() => {
                                        return Ok(WaitOk {
                                            done: true,
                                            exit_code: e.record.exit_code,
                                            queued: false,
                                            queue_ms: e.record.queue_ms,
                                        });
                                    }
                                    None => {
                                        return Ok(WaitOk {
                                            done: false,
                                            exit_code: None,
                                            queued: false,
                                            queue_ms: None,
                                        });
                                    }
                                    Some(_) => {}
                                }
                            }
                            tokio::select! {
                                biased;
                                _ = kill_rx.changed() => {}
                                _ = &mut grace => {
                                    let st = state.lock().unwrap();
                                    return match st.registry.tasks.get(task_id) {
                                        Some(e) if e.record.status.is_terminal() => Ok(WaitOk {
                                            done: true,
                                            exit_code: e.record.exit_code,
                                            queued: false,
                                            queue_ms: e.record.queue_ms,
                                        }),
                                        Some(e) => Ok(WaitOk {
                                            done: false,
                                            exit_code: None,
                                            queued: e.record.queued,
                                            queue_ms: e.record.queue_ms,
                                        }),
                                        None => Ok(WaitOk {
                                            done: false,
                                            exit_code: None,
                                            queued: false,
                                            queue_ms: None,
                                        }),
                                    };
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn handle_output(
    state: &Shared,
    conn_id: u64,
    task_id: &str,
    cursor: u64,
    max_bytes: u64,
) -> Result<OutputOk, ProtoError> {
    let cap = max_bytes.min(MAX_OUTPUT_READ) as usize;
    // Read a little past the cap so a character straddling it is visible.
    let want = cap + task::UTF8_LOOKAHEAD;
    enum Src {
        Ring(Vec<u8>),
        Disk(String),
    }
    let (src, status, exit_code, total_size) = {
        let st = state.lock().unwrap();
        let acc = access_for(&st, conn_id)?;
        let e = st.registry.visible(task_id, &acc)?;
        let out = e.output.lock().unwrap();
        let total = out.total_size;
        // Serve from the 64KB ring when the range is fully retained (§3.4);
        // otherwise fall back to the full on-disk stream.
        let ring_start = total.saturating_sub(out.ring.len() as u64);
        let src = if cursor >= ring_start && cursor < total {
            let skip = (cursor - ring_start) as usize;
            let avail = out.ring.len() - skip;
            Src::Ring(out.ring.slice(skip, avail.min(want)))
        } else {
            Src::Disk(e.record.output_path.clone())
        };
        (src, e.record.status, e.record.exit_code, total)
    };
    let mut bytes = match src {
        Src::Ring(b) => b,
        Src::Disk(path) => {
            task::read_file_range(std::path::Path::new(&path), cursor, want)
                .map_err(|e| ProtoError::new(E_INTERNAL, format!("read output: {e}")))?
                .0
        }
    };
    // §3.3: cut at a UTF-8 boundary, within the frame budget after escaping.
    // A truncated sequence at the end of the data is held back while the task
    // can still write the rest. (One straddling the cap never looks truncated:
    // the lookahead always holds the whole character.)
    let n = task::utf8_chunk_len(
        &bytes,
        cap,
        CHUNK_JSON_BUDGET,
        status == TaskStatus::Running,
    );
    bytes.truncate(n);
    let next_cursor = cursor + bytes.len() as u64;
    Ok(OutputOk {
        chunk: String::from_utf8_lossy(&bytes).into_owned(), // §3.3: UTF-8 lossy
        next_cursor,
        status,
        exit_code,
        total_size,
    })
}

fn handle_stop(
    state: &Shared,
    conn_id: u64,
    task_id: &str,
    reason: Option<&str>,
) -> Result<StopOk, ProtoError> {
    if let Some(r) = reason {
        if !STOP_REASONS.contains(&r) {
            return Err(ProtoError::new(
                E_BAD_REQUEST,
                format!(
                    "unknown stop reason {r:?} (expected one of {})",
                    STOP_REASONS.join(", ")
                ),
            ));
        }
    }
    let (pid, home, sid, queued) = {
        let mut st = state.lock().unwrap();
        let home = st.home.clone();
        let acc = access_for(&st, conn_id)?;
        let (pid, sid, queued) = {
            let e = st.registry.visible_mut(task_id, &acc)?;
            if !e.owns_live_group() {
                return Ok(StopOk {
                    already_ended: Some(AlreadyEnded {
                        status: e.record.status,
                        exit_code: e.record.exit_code,
                        signal: e.record.signal.clone(),
                    }),
                });
            }
            let queued = e.record.queued;
            e.request_kill(&end_reason_for_stop(reason));
            let pid = e.record.pid;
            let sid = e.record.session_id.clone();
            if queued {
                e.record.queued = false;
                e.record.status = TaskStatus::Killed;
                e.record.ended_at = Some(now_ms());
                e.record.end_reason = Some(end_reason_for_stop(reason));
                e.output.lock().unwrap().file.take();
                let _ = e.status_tx.send(TaskStatus::Killed);
                let _ = registry::persist_record(&home, &e.record);
            }
            (pid, sid, queued)
        };
        if queued {
            st.load_queue.retain(|q| q.task_id != task_id);
        }
        (pid, home, sid, queued)
    };
    crate::events::emit(
        &home,
        Some(&sid),
        "task.stop",
        Some(task_id),
        serde_json::json!({ "reason": reason.unwrap_or("tool") }),
    );
    if queued || pid == 0 {
        // No process yet: finalize as killed without signalling pid 0.
        if let Some(event) = queued_exit_event(state, task_id) {
            crate::events::emit(
                &home,
                Some(&sid),
                "task.exit",
                Some(task_id),
                serde_json::json!({
                    "status": "killed",
                    "end_reason": event_end_reason(&event),
                }),
            );
            send_event_to_session(state, &sid, event);
        }
        return Ok(StopOk {
            already_ended: None,
        });
    }
    // §3.3 stop: SIGTERM the process group, 2s grace, then SIGKILL.
    let _ = task::signal_group(pid, task::SIGTERM);
    spawn_kill_reaper(state, task_id, pid);
    Ok(StopOk {
        already_ended: None,
    })
}

fn handle_revoke_script_lease(
    state: &Shared,
    conn_id: u64,
    lease_id: &str,
) -> Result<RevokeScriptLeaseOk, ProtoError> {
    if lease_id.trim().is_empty() {
        return Err(ProtoError::new(E_BAD_REQUEST, "empty lease_id"));
    }
    let (sid, home, queued_ids, victims) = {
        let mut st = state.lock().unwrap();
        let h = st
            .conns
            .get(&conn_id)
            .ok_or_else(|| ProtoError::new(E_INTERNAL, "connection gone"))?;
        let sid = match &h.session_id {
            Some(s) => s.clone(),
            None => {
                return Err(ProtoError::new(
                    E_SESSION_REQUIRED,
                    "revoke_script_lease requires an extension session",
                ))
            }
        };
        let home = st.home.clone();
        record_revoked_lease(&mut st, &sid, lease_id);

        let queued_ids: Vec<String> = st
            .load_queue
            .iter()
            .filter(|q| q.session_id == sid && q.script_lease.as_deref() == Some(lease_id))
            .map(|q| q.task_id.clone())
            .collect();
        st.load_queue
            .retain(|q| !(q.session_id == sid && q.script_lease.as_deref() == Some(lease_id)));

        let now = now_ms();
        for tid in &queued_ids {
            if let Some(e) = st.registry.tasks.get_mut(tid) {
                if e.record.queued {
                    e.record.queued = false;
                    e.record.status = TaskStatus::Killed;
                    e.record.ended_at = Some(now);
                    e.record.end_reason = Some("stopped:script-lease".into());
                    e.output.lock().unwrap().file.take();
                    let _ = e.status_tx.send(TaskStatus::Killed);
                    let _ = registry::persist_record(&home, &e.record);
                    crate::events::emit(
                        &home,
                        Some(&sid),
                        "task.exit",
                        Some(tid),
                        serde_json::json!({"status": "killed", "end_reason": "stopped:script-lease"}),
                    );
                }
            }
        }

        let mut victims: Vec<(String, u32)> = Vec::new();
        for e in st.registry.tasks.values_mut() {
            let owned =
                e.record.session_id == sid && e.record.script_lease.as_deref() == Some(lease_id);
            if !owned || !e.owns_live_group() || e.record.pid == 0 {
                continue;
            }
            e.request_kill("stopped:script-lease");
            victims.push((e.record.task_id.clone(), e.record.pid));
        }
        (sid, home, queued_ids, victims)
    };
    crate::events::emit(
        &home,
        Some(&sid),
        "script_lease.revoked",
        None,
        serde_json::json!({
            "lease_id": lease_id,
            "cancelled_queued": queued_ids.len(),
            "stopped_running": victims.len(),
        }),
    );
    for (tid, pid) in &victims {
        let _ = task::signal_group(*pid, task::SIGTERM);
        spawn_kill_reaper(state, tid, *pid);
    }
    Ok(RevokeScriptLeaseOk {
        cancelled_queued: queued_ids.len(),
        stopped_running: victims.len(),
    })
}

/// A hosted child died. Stop the foreground shells it started so they do
/// not keep running with nobody reading their output.
fn stop_child_bash_of(state: &Shared, child_id: &str) {
    let victims: Vec<(String, u32, String)> = {
        let mut st = state.lock().unwrap();
        let mut victims = Vec::new();
        for e in st.registry.tasks.values_mut() {
            let ours = e.record.origin.as_ref().is_some_and(|origin| {
                origin.via == "child-bash" && origin.child_id.as_deref() == Some(child_id)
            });
            if !ours || !e.owns_live_group() {
                continue;
            }
            if e.record.status == TaskStatus::Running {
                e.request_kill("stopped:tool");
            }
            victims.push((
                e.record.task_id.clone(),
                e.record.pid,
                e.record.session_id.clone(),
            ));
        }
        victims
    };
    for (task_id, pid, sid) in victims {
        let home = state.lock().unwrap().home.clone();
        crate::events::emit(
            &home,
            Some(&sid),
            "task.stop",
            Some(&task_id),
            serde_json::json!({ "reason": "tool", "child_id": child_id }),
        );
        let _ = task::signal_group(pid, task::SIGTERM);
        spawn_kill_reaper(state, &task_id, pid);
    }
}

/// Observability: record that the extension moved a task to the background.
/// Idempotent (the first time is kept); a no-op on a finished task.
fn handle_mark_background(
    state: &Shared,
    conn_id: u64,
    task_id: &str,
) -> Result<UnitOk, ProtoError> {
    let (home, rec) = {
        let mut st = state.lock().unwrap();
        let home = st.home.clone();
        let acc = access_for(&st, conn_id)?;
        let e = st.registry.visible_mut(task_id, &acc)?;
        if e.record.status != TaskStatus::Running || e.record.backgrounded_at.is_some() {
            return Ok(UnitOk {});
        }
        e.record.backgrounded_at = Some(now_ms());
        let rec = e.record.clone();
        // Under the lock, like task.exit: the line cannot fall after a
        // concurrent exit's, nor after anyone sees `backgrounded_at`.
        crate::events::emit(
            &home,
            Some(&rec.session_id),
            "task.background",
            Some(task_id),
            serde_json::json!({ "after_ms": rec.backgrounded_at.unwrap_or(0).saturating_sub(rec.started_at) }),
        );
        (home, rec)
    };
    if let Err(e) = registry::persist_record(&home, &rec) {
        lifecycle::log_line(&home, &format!("persist {} failed: {e}", rec.task_id));
    }
    Ok(UnitOk {})
}

/// SIGKILL group `pgid` until nothing but (at most) its leader is left.
/// One `kill(-pgid)` can miss a process that is being forked while the
/// signal is delivered (seen on macOS: the runner's `sh`, or a child `sh`
/// forks, right at task start). Bounded: ~200 ms.
async fn kill_group_hard(pgid: u32) {
    for _ in 0..40 {
        let _ = task::signal_group(pgid, task::SIGKILL);
        tokio::time::sleep(Duration::from_millis(5)).await;
        if !crate::sys::group_has_others(pgid) {
            break;
        }
    }
}

/// After the grace, SIGKILL the *group* if anything in it may survive: the
/// leader, or descendants that ignored SIGTERM after the leader died. The
/// due time is kept in the entry (`kill_grace_until_ms`) so an in-place
/// upgrade re-arms the rest of the grace.
fn spawn_kill_reaper(state: &Shared, task_id: &str, pid: u32) {
    let clock = {
        let mut st = state.lock().unwrap();
        let due = st.clock.now_ms() + KILL_GRACE.as_millis() as u64;
        if let Some(e) = st.registry.tasks.get_mut(task_id) {
            e.kill_grace_until_ms = Some(due);
        }
        st.clock.clone()
    };
    arm_kill_reaper(state, task_id, pid, clock, KILL_GRACE);
}

/// Re-arm a stop's SIGKILL escalation with the time it had left.
#[cfg_attr(windows, allow(dead_code))]
pub fn rearm_kill_reaper(state: &Shared, task_id: &str, pid: u32, left: Duration) {
    let clock = state.lock().unwrap().clock.clone();
    arm_kill_reaper(state, task_id, pid, clock, left);
}

fn arm_kill_reaper(
    state: &Shared,
    task_id: &str,
    pid: u32,
    clock: crate::clock::Clock,
    grace: Duration,
) {
    let state2 = state.clone();
    let tid = task_id.to_string();
    tokio::spawn(async move {
        clock.sleep("kill-grace", grace).await;
        let group_live = {
            let mut st = state2.lock().unwrap();
            match st.registry.tasks.get_mut(&tid) {
                Some(e) => {
                    e.kill_grace_until_ms = None;
                    e.owns_live_group()
                }
                None => false,
            }
        };
        if group_live {
            kill_group_hard(pid).await;
        }
    });
}

/// Track a process group whose leader exited while members remain, until the
/// group empties. On POSIX the pid is not reused while that group exists.
/// On Windows `job_generation` is the job assigned for this pid; a later
/// task may reuse the pid, and a stale watcher must not drop that job.
pub fn spawn_group_watcher(state: &Shared, task_id: &str, pgid: u32, job_generation: u64) {
    let state2 = state.clone();
    let tid = task_id.to_string();
    let clock = state.lock().unwrap().clock.clone();
    tokio::spawn(async move {
        loop {
            clock.sleep("group-poll", GROUP_POLL).await;
            if crate::sys::group_has_others(pgid) {
                continue;
            }
            if let Some(e) = state2.lock().unwrap().registry.tasks.get_mut(&tid) {
                e.group_lingering = false;
            }
            #[cfg(windows)]
            crate::sys::drop_job(pgid, job_generation);
            #[cfg(not(windows))]
            let _ = job_generation;
            break;
        }
    });
}

struct ListFilter {
    _all: bool,
    session_id: Option<String>,
    paged: bool,
    after: Option<String>,
    task_ids: Option<Vec<String>>,
    exclude_child_bash: bool,
    running_only: bool,
    ended_since_ms: Option<u64>,
    include_ids: Vec<String>,
}

impl ListFilter {
    fn matches(
        &self,
        r: &TaskRecord,
        pinned: &HashSet<&str>,
        only: Option<&HashSet<&str>>,
    ) -> bool {
        if let Some(only) = only {
            if !only.contains(r.task_id.as_str()) {
                return false;
            }
        }
        if pinned.contains(r.task_id.as_str()) {
            return true;
        }
        if self.exclude_child_bash && r.origin.as_ref().is_some_and(|o| o.via == "child-bash") {
            return false;
        }
        if r.status != TaskStatus::Running {
            if self.running_only {
                return false;
            }
            if let Some(cutoff) = self.ended_since_ms {
                if r.ended_at.is_some_and(|ended| ended < cutoff) {
                    return false;
                }
            }
        }
        true
    }
}

fn handle_list(state: &Shared, conn_id: u64, filter: ListFilter) -> Result<ListOk, ProtoError> {
    let after = match filter.after.as_deref().map(parse_list_cursor) {
        None => None,
        Some(Some(c)) => Some(c),
        Some(None) => return Err(ProtoError::new(E_BAD_REQUEST, "list: bad `after` cursor")),
    };
    let only: Option<HashSet<&str>> = filter
        .task_ids
        .as_ref()
        .map(|ids| ids.iter().map(String::as_str).collect());
    let pinned: HashSet<&str> = filter.include_ids.iter().map(String::as_str).collect();
    let st = state.lock().unwrap();
    let acc = access_for(&st, conn_id)?;
    let mut tasks: Vec<TaskRecord> = st
        .registry
        .tasks
        .values()
        .filter(|e| match &acc {
            // §3.3: extension connections only ever see their own session.
            Access::Extension(sid) => e.record.session_id == *sid,
            // cli is admin: explicit session filter, otherwise everything.
            Access::Cli => match &filter.session_id {
                Some(s) => e.record.session_id == *s,
                None => true,
            },
        })
        .filter(|e| filter.matches(&e.record, &pinned, only.as_ref()))
        .map(|e| e.record.clone())
        .collect();
    // task_id breaks started_at ties, so pages have a total order.
    tasks.sort_by(|a, b| (a.started_at, &a.task_id).cmp(&(b.started_at, &b.task_id)));
    if !filter.paged && after.is_none() {
        return Ok(ListOk { tasks, next: None });
    }
    if let Some((at, tid)) = &after {
        tasks.retain(|r| (r.started_at, &r.task_id) > (*at, tid));
    }
    // Fill a page up to the frame budget; always at least one record.
    // Defensively clip an oversized legacy record's `command` on the wire copy
    // so a single huge record on disk can never permanently brick paged `list`.
    let mut size = 0usize;
    let mut take = 0usize;
    for r in &mut tasks {
        let mut n = serde_json::to_vec(r).map(|v| v.len() + 1).unwrap_or(0);
        if n > CHUNK_JSON_BUDGET && r.command.len() > crate::proto::MAX_RECORD_COMMAND_BYTES {
            r.command = crate::proto::truncate_utf8_bytes(
                &r.command,
                crate::proto::MAX_RECORD_COMMAND_BYTES,
            );
            n = serde_json::to_vec(r).map(|v| v.len() + 1).unwrap_or(0);
        }
        if take > 0 && size + n > CHUNK_JSON_BUDGET {
            break;
        }
        size += n;
        take += 1;
    }
    let next = (take < tasks.len()).then(|| list_cursor(&tasks[take - 1]));
    tasks.truncate(take);
    Ok(ListOk { tasks, next })
}

/// A paged `list` resumes after `<started_at>/<task_id>` of the last record
/// sent, so a record removed between pages cannot shift the rest.
fn list_cursor(r: &TaskRecord) -> String {
    format!("{}/{}", r.started_at, r.task_id)
}

fn parse_list_cursor(s: &str) -> Option<(u64, String)> {
    let (at, tid) = s.split_once('/')?;
    Some((at.parse().ok()?, tid.to_string()))
}

/// Subscribe to a task's output stream, replaying anything the fanout has
/// already advanced past. A late `watch` used to start at `delivered_cursor`
/// with no catch-up, so bytes that landed with no watchers (CI: the leading
/// `a` of `aé中😀b`) were never pushed.
async fn handle_watch_on(
    state: &Shared,
    conn_id: u64,
    task_id: &str,
    req_id: &str,
) -> Result<(), ProtoError> {
    let pending_ok = {
        let mut st = state.lock().unwrap();
        let acc = access_for(&st, conn_id)?;
        let e = st.registry.visible_mut(task_id, &acc)?;
        e.watchers.insert(conn_id);
        let path = e.record.output_path.clone();
        let to = e.delivered_cursor;
        let Some(h) = st.conns.get(&conn_id) else {
            return Err(ProtoError::new(E_INTERNAL, "connection gone"));
        };
        let tx = h.tx.clone();
        let from = {
            let mut written = h.written.lock().unwrap();
            // First watch starts at 0 so catch-up covers the gap; a repeat
            // watch keeps the cursor the writer already flushed (idempotent).
            *written.entry(task_id.to_string()).or_insert(0)
        };
        // ok before replay so the client sees the response, then the gap, then
        // live chunks — and all of it is ordered ahead of any fanout still
        // waiting on this same lock. If the bounded channel is temporarily
        // full, fall back to async `.send().await` outside the lock so the
        // reply is never silently dropped.
        let ok_frame = encode_ok(req_id, &UnitOk {});
        let pending_ok = match tx.try_send(ok_frame) {
            Ok(()) => None,
            Err(tokio::sync::mpsc::error::TrySendError::Full(frame)) => Some((tx.clone(), frame)),
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => None,
        };
        let monitor = st
            .registry
            .tasks
            .get(task_id)
            .and_then(|e| e.monitor.as_ref());
        queue_output_replay(&tx, task_id, &path, from, to, monitor);
        pending_ok
    };
    if let Some((tx, frame)) = pending_ok {
        let _ = tx.send(frame).await;
    }
    Ok(())
}

fn handle_unwatch(state: &Shared, conn_id: u64, task_id: &str) -> Result<UnitOk, ProtoError> {
    let mut st = state.lock().unwrap();
    let acc = access_for(&st, conn_id)?;
    let e = st.registry.visible_mut(task_id, &acc)?;
    e.watchers.remove(&conn_id);
    Ok(UnitOk {})
}

/// Queue `[from, to)` from the on-disk output onto `tx` as `output` events.
/// `to` is on a character boundary (fanout never counts a held-back tail).
fn queue_output_replay(
    tx: &OutTx,
    task_id: &str,
    path: &str,
    from: u64,
    to: u64,
    monitor: Option<&crate::monitor::MonitorState>,
) {
    let mut cursor = from.max(to.saturating_sub(REPLAY_MAX));
    // The last raw byte may have been written before its progress/EOF metadata.
    // Replay records at that same cursor too; consumers track record identity
    // separately from their raw-byte cursor.
    if let Some(records) = monitor.and_then(|m| m.replay_at(cursor)) {
        if !records.is_empty() {
            let ev = encode_event_bytes(&EventKind::Output {
                task_id: task_id.to_string(),
                chunk: String::new(),
                next_cursor: cursor,
                monitor_records: Some(records),
                monitor_records_dropped: None,
            });
            if tx.try_send(OutFrame::output(ev, task_id, cursor)).is_err() {
                return;
            }
        }
    }
    while cursor < to {
        // One byte can be one empty-line record. Cap monitor raw slices so
        // worst-case metadata expansion remains well below the 4 MiB frame.
        let limit = if monitor.is_some() { 4096 } else { 256 * 1024 };
        let want = ((to - cursor) as usize).min(limit);
        let Ok((bytes, _)) = task::read_file_range(std::path::Path::new(path), cursor, want) else {
            break;
        };
        if bytes.is_empty() {
            break;
        }
        let n = task::utf8_chunk_len(
            &bytes,
            want,
            CHUNK_JSON_BUDGET,
            cursor + (bytes.len() as u64) < to,
        )
        .max(1);
        let chunk = &bytes[..n.min(bytes.len())];
        let start = cursor;
        cursor += chunk.len() as u64;
        let ev = encode_event_bytes(&EventKind::Output {
            task_id: task_id.to_string(),
            chunk: String::from_utf8_lossy(chunk).into_owned(),
            next_cursor: cursor,
            monitor_records: monitor.and_then(|m| m.replay(start, cursor)),
            monitor_records_dropped: None,
        });
        if tx.try_send(OutFrame::output(ev, task_id, cursor)).is_err() {
            break; // queue full: the client catches up with output(cursor)
        }
    }
}

fn disconnect_reason(why: &str, session: &SessionEntry) -> String {
    if why != "closed" {
        return why.to_string();
    }
    if session.ended_clean {
        return "shutdown".into();
    }
    if session.pi_pid != 0 && !crate::sys::pid_alive(session.pi_pid) {
        return "crash".into();
    }
    "closed".into()
}

fn handle_shutdown_session(state: &Shared, conn_id: u64) -> Result<ShutdownSessionOk, ProtoError> {
    let (victims, home, sid) = {
        let mut st = state.lock().unwrap();
        let h = st
            .conns
            .get(&conn_id)
            .ok_or_else(|| ProtoError::new(E_INTERNAL, "connection gone"))?;
        let sid = match &h.session_id {
            Some(s) => s.clone(),
            None => {
                return Err(ProtoError::new(
                    E_SESSION_REQUIRED,
                    "shutdown_session requires an extension session",
                ))
            }
        };
        // (task_id, pgid, was_running): lingering groups of finished tasks are
        // killed too, but only running tasks are reported as stopped.
        let mut v = Vec::new();
        for e in st.registry.tasks.values_mut() {
            if e.record.session_id == sid && e.owns_live_group() {
                let running = e.record.status == TaskStatus::Running;
                if running {
                    e.request_kill(end_reason::SESSION_END);
                }
                v.push((e.record.task_id.clone(), e.record.pid, running));
            }
        }
        if let Some(session) = st.sessions.get_mut(&sid) {
            session.ended_clean = true;
        }
        (v, st.home.clone(), sid)
    };
    for (tid, pid, running) in &victims {
        if *running {
            crate::events::emit(
                &home,
                Some(&sid),
                "task.stop",
                Some(tid),
                serde_json::json!({ "reason": "session-end" }),
            );
        }
        let _ = task::signal_group(*pid, task::SIGTERM);
        spawn_kill_reaper(state, tid, *pid);
    }
    Ok(ShutdownSessionOk {
        stopped: victims
            .into_iter()
            .filter(|(_, _, running)| *running)
            .map(|(t, _, _)| t)
            .collect(),
    })
}

fn handle_status(
    state: &Shared,
    _conn_id: u64,
    include_sessions: Option<bool>,
    include_disconnected: Option<bool>,
) -> Result<StatusOk, ProtoError> {
    let include_disconnected = include_disconnected.unwrap_or(true);
    let messaging = messaging_status(state);
    let st = state.lock().unwrap();
    let now = now_ms();
    let connected_count = st.sessions.values().filter(|s| s.conn_id.is_some()).count();
    let total_count = st.sessions.len();
    let session_counts = SessionCounts {
        connected: connected_count,
        disconnected: total_count.saturating_sub(connected_count),
        total: total_count,
    };
    // One read, so `warm_agents` and `sessions` cannot disagree.
    let warm = st.hosted.warm_children();
    let warm_agents = warm.iter().map(|(child, _)| child.clone()).collect();
    let (sessions, sessions_truncated) = if include_sessions == Some(false) {
        (Vec::new(), false)
    } else {
        // Sessions owning live/lingering tasks or warm agents stay visible even
        // after disconnect so `sessions`/`ls`/`top` never lose running work.
        let live_work = active_session_ids_with(&st, &warm);
        // Prioritize connected sessions, then disconnected-with-live-work, then
        // (only when `include_disconnected` is set) newest disconnected sessions.
        let mut selected: Vec<(&str, &SessionEntry, u8)> = st
            .sessions
            .iter()
            .filter_map(|(sid, s)| {
                if s.conn_id.is_some() {
                    Some((sid.as_str(), s, 0u8))
                } else if live_work.contains(sid) {
                    Some((sid.as_str(), s, 1u8))
                } else if include_disconnected {
                    Some((sid.as_str(), s, 2u8))
                } else {
                    None
                }
            })
            .collect();
        selected.sort_by(|a, b| {
            a.2.cmp(&b.2)
                .then_with(|| b.1.last_seen.cmp(&a.1.last_seen))
        });
        let mut out = Vec::with_capacity(selected.len().min(256));
        let mut budget = 0usize;
        let mut truncated = false;
        for (sid, s, _) in selected {
            let info = SessionInfo {
                session_id: sid.to_string(),
                pi_pid: s.pi_pid,
                connected: s.conn_id.is_some(),
                cwd: s.cwd.clone(),
                extension_version: s.extension_version.clone(),
                protocol: s.protocol,
                connected_at: s.connected_at,
                last_seen: if s.conn_id.is_some() {
                    now
                } else {
                    s.last_seen
                },
            };
            let approx = 160
                + info.session_id.len()
                + info.cwd.as_deref().map_or(0, str::len)
                + info.extension_version.as_deref().map_or(0, str::len);
            if !out.is_empty() && budget + approx > STATUS_SESSIONS_BUDGET {
                truncated = true;
                break;
            }
            budget += approx;
            out.push(info);
        }
        (out, truncated)
    };
    let running = st
        .registry
        .tasks
        .values()
        .filter(|e| e.record.status == TaskStatus::Running)
        .count();
    let terminal = st.registry.tasks.len() - running;
    let load = load_status_locked(&st);
    Ok(StatusOk {
        version: crate::VERSION.to_string(),
        pid: std::process::id(),
        uptime_ms: now.saturating_sub(st.started_at_ms),
        sessions,
        session_counts: Some(session_counts),
        sessions_truncated,
        warm_agents: Some(warm_agents),
        task_counts: TaskCounts { running, terminal },
        agent_capacity: None,
        load_scheduler: Some(load),
        protocol: PROTOCOL,
        generation: st.generation,
        last_upgrade: st.last_upgrade.clone(),
        exe: crate::handover::exe_path()
            .ok()
            .map(|p| p.display().to_string()),
        messaging: Some(messaging),
    })
}

/// How deep the `record` or `request` of an event may be for its frame to go
/// as it is, and how deep a trimmed one is left.
const PAYLOAD_MAX_DEPTH: usize = 64;
/// The same for the `usage` a trimmed record keeps.
const USAGE_MAX_DEPTH: usize = 8;
/// Longest identifier or lifecycle string a trimmed event carries.
const EVENT_ID_MAX_BYTES: usize = 4 << 10;

/// `value` with its payload cut down: strings to `text` bytes, arrays and
/// objects to `items` entries. What names a part of it stays, as do the other
/// lifecycle fields, cut down like any value.
fn trim_payload(
    value: &serde_json::Value,
    text: usize,
    items: usize,
    depth: usize,
) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::String(s) => Value::String(crate::proto::truncate_utf8_bytes(s, text)),
        Value::Array(_) | Value::Object(_) if depth == 0 => Value::Null,
        Value::Array(list) => list
            .iter()
            .take(items)
            .map(|v| trim_payload(v, text, items, depth - 1))
            .collect(),
        Value::Object(fields) => {
            let mut others = 0;
            let kept = fields.iter().filter_map(|(key, v)| {
                let v = match key.as_str() {
                    // A name only while it is a plain value: anything nested
                    // under such a key is payload like the rest.
                    "type" | "id" | "role" | "toolCallId" | "toolName" | "stopReason"
                        if !v.is_object() && !v.is_array() =>
                    {
                        trim_payload(v, EVENT_ID_MAX_BYTES, items, 0)
                    }
                    "usage" | "isError" | "aborted" | "message" | "errorMessage" | "content"
                    | "args" => trim_payload(v, text, items, depth - 1),
                    _ => {
                        others += 1;
                        if others > items {
                            return None;
                        }
                        trim_payload(v, text, items, depth - 1)
                    }
                };
                Some((key.clone(), v))
            });
            Value::Object(kept.collect())
        }
        other => other.clone(),
    }
}

/// Copy onto `trimmed` what says which event `record` is, of what and how it
/// ended: its own fields and its `message`'s, however large the rest of either.
/// Identifiers are cut to [`EVENT_ID_MAX_BYTES`], never dropped. No deeper
/// `message` is looked at: what is kept must not grow with the record's depth.
fn keep_identity(trimmed: &mut serde_json::Value, record: &serde_json::Value, usage: bool) {
    keep_fields(trimmed, record, usage);
    let Some(message) = record.get("message").filter(|m| m.is_object()) else {
        return;
    };
    let mut kept = serde_json::json!({});
    keep_fields(&mut kept, message, usage);
    let (Some(kept), Some(fields)) = (kept.as_object_mut(), trimmed.as_object_mut()) else {
        return;
    };
    if !kept.is_empty() {
        let into = fields
            .entry("message")
            .or_insert_with(|| serde_json::json!({}));
        if let Some(into) = into.as_object_mut() {
            into.append(kept);
        }
    }
}

/// [`keep_identity`] for one level.
fn keep_fields(trimmed: &mut serde_json::Value, record: &serde_json::Value, usage: bool) {
    for key in [
        "type",
        "id",
        "role",
        "toolCallId",
        "toolName",
        "stopReason",
        "isError",
        "aborted",
    ] {
        if let Some(v) = record.get(key).filter(|v| !v.is_object() && !v.is_array()) {
            trimmed[key] = trim_payload(v, EVENT_ID_MAX_BYTES, 0, 0);
        }
    }
    if let Some(v) = record.get("usage").filter(|_| usage) {
        trimmed["usage"] = trim_payload(v, 64, 16, USAGE_MAX_DEPTH);
    }
}

/// An oversized `agent_rpc` record: the same event, marked
/// `payload_truncated`, with as much of its payload as fits a frame.
fn encode_trimmed_rpc(child_id: &str, record: &serde_json::Value, original: usize) -> OutFrame {
    let encode = |mut record: serde_json::Value| {
        if let Some(fields) = record.as_object_mut() {
            fields.insert("payload_truncated".into(), true.into());
            fields.insert("original_bytes".into(), original.into());
        }
        encode_event(&EventKind::AgentRpc {
            child_id: child_id.to_string(),
            record,
        })
    };
    let fits = |frame: &OutFrame| frame.bytes.len() <= MAX_FRAME_SIZE as usize;
    let identified = |mut trimmed: serde_json::Value, usage: bool| {
        if trimmed.is_object() {
            keep_identity(&mut trimmed, record, usage);
        }
        encode(trimmed)
    };
    for (text, items) in [(64 << 10, 1_000), (4 << 10, 100), (256, 8), (64, 0)] {
        let frame = identified(trim_payload(record, text, items, PAYLOAD_MAX_DEPTH), true);
        if fits(&frame) {
            return frame;
        }
    }
    // No payload at all. Without `usage` this is a handful of bounded strings.
    let frame = identified(serde_json::json!({}), true);
    if fits(&frame) {
        return frame;
    }
    identified(serde_json::json!({}), false)
}

/// Cut every string of an oversized event: free text to
/// [`MAX_LAST_TEXT_BYTES`], ids, names and paths to [`EVENT_ID_MAX_BYTES`].
/// `record` and `request` are payload, trimmed by their own rules.
///
/// [`MAX_LAST_TEXT_BYTES`]: crate::proto::MAX_LAST_TEXT_BYTES
fn cut_event_strings(value: &mut serde_json::Value, key: &str) {
    use serde_json::Value;
    match value {
        Value::String(s) => {
            let max = match key {
                "command" | "chunk" | "message" | "last_text" => crate::proto::MAX_LAST_TEXT_BYTES,
                _ => EVENT_ID_MAX_BYTES,
            };
            *s = crate::proto::truncate_utf8_bytes(s, max);
        }
        Value::Array(list) => list.iter_mut().for_each(|v| cut_event_strings(v, key)),
        Value::Object(fields) => fields
            .iter_mut()
            .filter(|(key, _)| !matches!(key.as_str(), "record" | "request"))
            .for_each(|(key, v)| cut_event_strings(v, key)),
        _ => {}
    }
}

/// Whether `value` holds objects and arrays more than `levels` deep.
fn deeper_than(value: &serde_json::Value, levels: usize) -> bool {
    use serde_json::Value;
    let below = |v| deeper_than(v, levels - 1);
    match value {
        Value::Array(list) => levels == 0 || list.iter().any(below),
        Value::Object(fields) => levels == 0 || fields.values().any(below),
        _ => false,
    }
}

/// Encode an `EventKind` so that its readers can take it: within
/// `MAX_FRAME_SIZE`, and its payload within [`PAYLOAD_MAX_DEPTH`], since a
/// frame parses only 127 levels deep and its envelope is one of them. What is
/// not is cut down instead of being dropped silently by `writer_task` or
/// refused by the reader. An intercom frame is left whole: [`relay_push`]
/// tells its sender that it did not fit.
// deferred: refusing ids over `EVENT_ID_MAX_BYTES` where they come in; only an event too large for a frame has them cut | impact: a decision request with such a `request_id` is named by a cut one, so the reply finds nothing and the child waits out the 10 minutes | trigger: a client that makes ids that long
fn encode_bounded_event(event: &EventKind) -> OutFrame {
    let frame = encode_event(event);
    let original = frame.bytes.len();
    let fits = original <= MAX_FRAME_SIZE as usize;
    let cut_id = |id: &str| crate::proto::truncate_utf8_bytes(id, EVENT_ID_MAX_BYTES);
    match event {
        EventKind::AgentRpc { child_id, record }
            if !fits || deeper_than(record, PAYLOAD_MAX_DEPTH) =>
        {
            encode_trimmed_rpc(&cut_id(child_id), record, original)
        }
        EventKind::AgentUi { child_id, request }
            if !fits || deeper_than(request, PAYLOAD_MAX_DEPTH) =>
        {
            let mut named = serde_json::json!({
                "id": request.get("id").filter(|v| !v.is_object() && !v.is_array()),
                "method": request.get("method").and_then(|v| v.as_str()).unwrap_or("unknown"),
                "truncated": true,
                "original_bytes": original,
            });
            cut_event_strings(&mut named, "");
            encode_event(&EventKind::AgentUi {
                child_id: cut_id(child_id),
                request: named,
            })
        }
        EventKind::Intercom { .. } => frame,
        _ if fits => frame,
        // What is left holds only strings and lists of records.
        _ => {
            let mut value = serde_json::json!(event);
            cut_event_strings(&mut value, "");
            serde_json::from_value::<EventKind>(value).map_or(frame, |cut| encode_event(&cut))
        }
    }
}

/// The bridge's mesh state. Takes the state lock only to clone the bridge
/// slots, never while a slot lock is held.
fn messaging_status(state: &Shared) -> MessagingStatus {
    let (rt_slot, error_slot) = {
        let st = state.lock().unwrap();
        (st.intercom_rt.clone(), st.intercom_error.clone())
    };
    let runtime = rt_slot.lock().unwrap().clone();
    match runtime {
        Some(rt) => rt.messaging_status(),
        None => {
            let error = error_slot.lock().unwrap().clone().unwrap_or_default();
            let disabled = crate::intercom::bridge_off_on_purpose(&error);
            MessagingStatus {
                state: if disabled { "inactive" } else { "unavailable" }.into(),
                error: crate::intercom::bridge_error_shown(&error).to_string(),
                ..Default::default()
            }
        }
    }
}

async fn handle_network_status(state: &Shared) -> Result<NetworkStatusOk, ProtoError> {
    let (rt_slot, error_slot, home) = {
        let st = state.lock().unwrap();
        (
            st.intercom_rt.clone(),
            st.intercom_error.clone(),
            st.home.clone(),
        )
    };
    let runtime = rt_slot.lock().unwrap().clone();
    if let Some(rt) = runtime {
        return Ok(rt.network_status().await);
    }
    let error = error_slot.lock().unwrap().clone().unwrap_or_default();
    Ok(crate::intercom::offline_network_status(&home, &error))
}

/// Wake mesh dialers out of backoff. Refuses when mesh is inactive,
/// messaging failed to start, or messaging is local-only.
fn handle_messaging_reconnect(state: &Shared) -> Result<UnitOk, ProtoError> {
    let (rt_slot, error_slot) = {
        let st = state.lock().unwrap();
        (st.intercom_rt.clone(), st.intercom_error.clone())
    };
    let runtime = rt_slot.lock().unwrap().clone();
    match runtime {
        Some(rt) if rt.cfg.local_only => Err(ProtoError::new(
            E_INTERCOM_DISABLED,
            "messaging is local-only; there is no mesh to reconnect",
        )),
        Some(rt) => {
            if rt.mesh_is_inactive() {
                return Err(ProtoError::new(
                    E_INTERCOM_DISABLED,
                    "mesh is inactive; there is nothing to reconnect",
                ));
            }
            rt.mesh_reconnect_now();
            Ok(UnitOk {})
        }
        None => {
            let error = error_slot
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| "bridge not running".to_string());
            let code = if crate::intercom::bridge_off_on_purpose(&error) {
                E_INTERCOM_DISABLED
            } else {
                E_INTERCOM_UNAVAILABLE
            };
            Err(ProtoError::new(code, error))
        }
    }
}

async fn handle_mesh_transfer_root(
    state: &Shared,
    target: &str,
) -> Result<MeshTransferRootOk, ProtoError> {
    let (rt_slot, error_slot) = {
        let st = state.lock().unwrap();
        (st.intercom_rt.clone(), st.intercom_error.clone())
    };
    let runtime = rt_slot.lock().unwrap().clone();
    match runtime {
        Some(rt) if rt.cfg.local_only => Err(ProtoError::new(
            E_INTERCOM_DISABLED,
            "messaging is local-only; there is no mesh to transfer root",
        )),
        Some(rt) => {
            if rt.mesh_is_inactive() {
                return Err(ProtoError::new(
                    E_INTERCOM_DISABLED,
                    "mesh is inactive; cannot transfer root",
                ));
            }
            match rt.mesh_transfer_root(target).await {
                Ok((target_name, target_fingerprint)) => Ok(MeshTransferRootOk {
                    target_name,
                    target_fingerprint,
                }),
                Err(err) => Err(ProtoError::new(E_BAD_REQUEST, err)),
            }
        }
        None => {
            let error = error_slot
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| "bridge not running".to_string());
            let code = if crate::intercom::bridge_off_on_purpose(&error) {
                E_INTERCOM_DISABLED
            } else {
                E_INTERCOM_UNAVAILABLE
            };
            Err(ProtoError::new(code, error))
        }
    }
}

async fn handle_supervise(state: &Shared, conn_id: u64) -> Result<SuperviseOk, ProtoError> {
    let sender = {
        let mut st = state.lock().unwrap();
        if st.shutdown || st.upgrading {
            return Err(ProtoError::new(
                E_INTERNAL,
                "manager is shutting down or upgrading",
            ));
        }
        let Some(conn) = st
            .conns
            .get_mut(&conn_id)
            .filter(|conn| conn.role == ConnRole::Cli)
        else {
            return Err(ProtoError::new(
                E_FORBIDDEN,
                "supervise is a cli-only operation",
            ));
        };
        conn.supervisor = true;
        st.supervision.clone()
    };
    let (reply, response) = tokio::sync::oneshot::channel();
    sender
        .send(SupervisionRequest {
            reload: false,
            reply: Some(reply),
        })
        .map_err(|_| ProtoError::new(E_INTERNAL, "manager stopped before supervising"))?;
    let intercom = response
        .await
        .map_err(|_| ProtoError::new(E_INTERNAL, "manager stopped before supervising"))?;
    Ok(SuperviseOk { intercom })
}

async fn handle_reload_messaging(state: &Shared) -> Result<ReloadMessagingOk, ProtoError> {
    let sender = {
        let st = state.lock().unwrap();
        if st.shutdown || st.upgrading {
            return Err(ProtoError::new(
                E_INTERNAL,
                "manager is shutting down or upgrading",
            ));
        }
        st.supervision.clone()
    };
    let (reply, response) = tokio::sync::oneshot::channel();
    sender
        .send(SupervisionRequest {
            reload: true,
            reply: Some(reply),
        })
        .map_err(|_| ProtoError::new(E_INTERNAL, "manager stopped before reloading messaging"))?;
    let _ = response
        .await
        .map_err(|_| ProtoError::new(E_INTERNAL, "manager stopped before reloading messaging"))?;
    let status = messaging_status(state);
    Ok(ReloadMessagingOk {
        state: status.state,
        error: status.error,
    })
}

// ---------------------------------------------------------------------------
// Intercom ports (protocol 7): the extension's messaging bridge over the
// manager connection
// ---------------------------------------------------------------------------

const E_INTERCOM_DISABLED: &str = "E_INTERCOM_DISABLED";
const E_INTERCOM_UNAVAILABLE: &str = "E_INTERCOM_UNAVAILABLE";
/// The bridge restarted under this port; re-register and retry idempotent
/// ops. `send` is never retried by the extension.
const E_INTERCOM_RESET: &str = "E_INTERCOM_RESET";

/// Publish the current bridge (and why it is down) for `intercom` requests.
/// Brief locked access: callers only clone the runtime Arc out of it.
/// Returns true when the published bridge (or its error) changed.
fn publish_bridge(
    state: &Shared,
    intercom: &Option<crate::intercom::Running>,
    bridge_error: &Option<String>,
) -> bool {
    let (rt_slot, error_slot) = {
        let st = state.lock().unwrap();
        (st.intercom_rt.clone(), st.intercom_error.clone())
    };
    let mut rt_guard = rt_slot.lock().unwrap();
    let changed = match rt_guard.as_ref() {
        Some(rt) => intercom
            .as_ref()
            .is_none_or(|running| !Arc::ptr_eq(rt, &running.runtime)),
        None => intercom.is_some(),
    } || *error_slot.lock().unwrap() != *bridge_error;
    if changed {
        *rt_guard = intercom.as_ref().map(|running| running.runtime.clone());
        *error_slot.lock().unwrap() = bridge_error.clone();
    }
    changed
}

/// The bridge changed (restarted or stopped): existing ports belong to the
/// old runtime. Signal each worker to close its old port, fence queued ops,
/// then publish `intercom_reset` so the extension re-registers as if its
/// socket had closed. A supervision lease flip without a restart leaves
/// ports alone.
async fn bridge_changed(
    state: &Shared,
    intercom: &Option<crate::intercom::Running>,
    bridge_error: &Option<String>,
) {
    if publish_bridge(state, intercom, bridge_error) {
        reset_intercom_ports(state).await;
    }
}

async fn reset_intercom_ports(state: &Shared) {
    let entries: Vec<IntercomEntry> = {
        // Both locks, brief: same order as enqueue_intercom_op. Entries
        // STAY in the map: each connection keeps its one worker, so wire
        // order survives the reset.
        let st = state.lock().unwrap();
        let guard = st.intercom_ports.lock().unwrap();
        guard
            .values()
            .map(|e| IntercomEntry {
                tx: e.tx.clone(),
                shutdown: e.shutdown.clone(),
                reset: e.reset.clone(),
            })
            .collect()
    };
    for entry in entries {
        entry.reset.send_modify(|generation| *generation += 1);
    }
}

/// Close one connection's queue (socket close, session rebind). Brief:
/// signals the worker, which cancels any in-flight op and closes the port;
/// teardown never waits on the op itself.
async fn close_intercom_port(state: &Shared, conn_id: u64) {
    let entry = {
        let st = state.lock().unwrap();
        let mut guard = st.intercom_ports.lock().unwrap();
        guard.remove(&conn_id)
    };
    if let Some(entry) = entry {
        let _ = entry.shutdown.send(true);
        // Dropping the sender ends the worker's queue once it drains.
        drop(entry);
    }
}

/// The one writer of a connection's intercom port: its push frames, as
/// `intercom` events, and what its worker answers (op responses,
/// `intercom_reset`), in the order they were queued. An answer is written
/// after every push queued for the port before it; the worker never writes
/// to the connection itself. The relay ends once the worker is done and
/// everything it answered is written, or with the connection's output
/// channel.
async fn intercom_port_relay(
    mut pushes: mpsc::Receiver<crate::intercom::Push>,
    mut answers: mpsc::Receiver<OutFrame>,
    out: OutTx,
) {
    loop {
        let alive = tokio::select! {
            biased;
            answer = answers.recv() => match answer {
                Some(answer) => {
                    // The pushes queued by now include every one queued
                    // before the answer. They go first, and only they: a
                    // push queued later waits behind the answer, so a
                    // stream of pushes cannot hold an answer back.
                    let mut alive = true;
                    for _ in 0..pushes.len() {
                        let Ok(push) = pushes.try_recv() else { break };
                        alive = relay_push(push, &out).await;
                        if !alive {
                            break;
                        }
                    }
                    alive && out.send(answer).await.is_ok()
                }
                // The worker is done and all it answered is written. A
                // push still queued was for its port, which is closed: it
                // goes with the relay, its outcome unknown to its sender.
                None => return,
            },
            push = pushes.recv() => match push {
                Some(push) => relay_push(push, &out).await,
                None => return,
            },
        };
        if !alive {
            break;
        }
    }
    // The connection is gone: take no more answers, and fail whatever is
    // still queued.
    drop(answers);
    while let Some(push) = pushes.recv().await {
        if let Some(reply) = push.written {
            let _ = reply.send(Err("connection closed".to_string()));
        }
        drop(push.fence);
    }
}

/// Write one push frame; false once the connection is gone.
/// `Push::written` resolves only after the frame was actually written to
/// the socket (or failed), because delivered/read receipt semantics depend
/// on it; `Push::fence` is released with the ack. An oversized frame is
/// settled as an error without touching the connection.
async fn relay_push(push: crate::intercom::Push, out: &OutTx) -> bool {
    let frame = encode_event(&EventKind::Intercom { frame: push.value });
    let written = if frame.bytes.len() > MAX_FRAME_SIZE as usize {
        Err("intercom frame exceeds the 4 MiB limit".to_string())
    } else {
        let (ack, wait) = tokio::sync::oneshot::channel();
        match out.send(OutFrame::ack(frame.bytes, ack)).await {
            Ok(()) => wait
                .await
                .unwrap_or_else(|_| Err("connection closed before write".to_string())),
            // The connection is gone; nothing more can be delivered.
            Err(_) => return false,
        }
    };
    if let Some(reply) = push.written {
        let _ = reply.send(written);
    }
    drop(push.fence);
    true
}

/// Serve one intercom op for a manager connection (protocol 7). Extension
/// parent connections only: the daemon keeps one port per connection and
/// answers with the op's result; frames for the session arrive as
/// `intercom` events. When the bridge is down the request fails with a
/// structured error (`disabled` vs `unavailable: <why>`).
/// Queue one intercom op for a connection. Called from the connection's
/// read loop, so a connection's ops are serialized per connection in wire
/// order by its worker — the same sequential semantics a client socket
/// connection has. The map lock is held only to look up or create the
/// queue, never across an op.
fn enqueue_intercom_op(
    state: &Shared,
    conn_id: u64,
) -> Result<mpsc::Sender<IntercomOp>, ProtoError> {
    let ports = {
        let st = state.lock().unwrap();
        st.intercom_ports.clone()
    };
    // The daemon-state lock is taken before the ports lock here and in
    // close/reset, so the connection liveness check cannot race teardown.
    let st = state.lock().unwrap();
    let handle = st
        .conns
        .get(&conn_id)
        .ok_or_else(|| ProtoError::new(E_INTERNAL, "connection gone"))?;
    if handle.kind != ClientKind::Extension {
        return Err(ProtoError::new(
            E_FORBIDDEN,
            "intercom is available to extension sessions only",
        ));
    }
    match handle.role {
        ConnRole::Parent => {}
        ConnRole::Cli => {
            return Err(ProtoError::new(
                E_FORBIDDEN,
                "intercom is available to pi sessions, not the cli",
            ))
        }
        ConnRole::Child => {
            return Err(ProtoError::new(
                E_FORBIDDEN,
                "intercom is not available to a hosted child",
            ))
        }
    }
    let session_id = handle
        .session_id
        .clone()
        .ok_or_else(|| ProtoError::new(E_SESSION_REQUIRED, "intercom requires a session"))?;
    let pi_pid = st
        .sessions
        .get(&session_id)
        .map(|entry| entry.pi_pid)
        .unwrap_or(0);
    let mut guard = ports.lock().unwrap();
    if let Some(entry) = guard.get(&conn_id) {
        return Ok(entry.tx.clone());
    }
    let (tx, rx) = mpsc::channel::<IntercomOp>(64);
    let (shutdown, shutdown_rx) = tokio::sync::watch::channel(false);
    // Bumped on every bridge restart so the worker drops its (dead-runtime)
    // port and answers queued ops deterministically instead of racing a
    // replacement worker.
    let (reset, mut reset_rx) = tokio::sync::watch::channel(0u64);
    // Mark only the initial generation seen before spawning. A reset that
    // lands after this point must remain visible even if the worker has not
    // reached its first poll yet.
    let _ = reset_rx.borrow_and_update();
    let out = handle.tx.clone();
    let worker_state = state.clone();
    tokio::spawn(intercom_worker(
        worker_state,
        conn_id,
        session_id,
        pi_pid,
        rx,
        out,
        shutdown_rx,
        reset_rx,
    ));
    guard.insert(
        conn_id,
        IntercomEntry {
            tx: tx.clone(),
            shutdown,
            reset,
        },
    );
    Ok(tx)
}

/// A watch pair whose receiver's initial value is already seen, so
/// `changed()` pends until a real signal. The SENDER IS RETURNED TOO and
/// must be kept alive for as long as the receiver is used: `changed()` on
/// a receiver whose sender was dropped completes immediately with an error,
/// which would busy-loop the worker's select.
fn idle_watch() -> (
    tokio::sync::watch::Sender<bool>,
    tokio::sync::watch::Receiver<bool>,
) {
    let (tx, mut rx) = tokio::sync::watch::channel(false);
    let _ = rx.borrow_and_update();
    (tx, rx)
}

/// Serve one connection's intercom ops in wire order. The worker owns the
/// port; it re-reads the bridge runtime before every op, so a restart or a
/// reset can never leave a port attached to a dead runtime, and it never
/// holds anything but the port across an op: a slow op delays only that
/// connection's later intercom ops, never other sessions, and never the
/// accept loop's close/reset paths. Its answers and the port's push frames
/// share one writer (`intercom_port_relay`), so the session reads them in
/// the order the daemon queued them.
#[allow(unused_assignments)] // the watch senders matter alive, not read
#[allow(clippy::too_many_arguments)] // the connection context plus its three wake sources
async fn intercom_worker(
    state: Shared,
    _conn_id: u64,
    session_id: String,
    pi_pid: u32,
    mut ops: mpsc::Receiver<IntercomOp>,
    connection: OutTx,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    mut reset: tokio::sync::watch::Receiver<u64>,
) {
    let (push_tx, push_rx) = mpsc::channel::<crate::intercom::Push>(128);
    // Everything this worker answers goes through the relay, behind the
    // pushes already queued for the port.
    let (out, answers) = mpsc::channel::<OutFrame>(64);
    let mut relay = tokio::spawn(intercom_port_relay(push_rx, answers, connection));
    // The port and its bridge runtime; the watches start never-fired and
    // are replaced with each port so an unpublish interrupts the wait
    // below. The senders are never read; keeping them alive is what
    // matters (a dropped sender makes changed() complete immediately).
    let mut port: Option<crate::intercom::port::Port> = None;
    let mut port_rt: Option<crate::intercom::Shared> = None;
    let (mut unpublished_tx, mut unpublished) = idle_watch();
    let _ = &unpublished_tx;
    loop {
        // (Re)create the port whenever the bridge runtime changed under it.
        let current = current_intercom_rt(&state);
        let on_current = matches!((&port_rt, &current), (Some(rt), Some(now)) if std::sync::Arc::ptr_eq(rt, now));
        if !on_current {
            if let Some(mut old) = port.take() {
                let _ = old.close().await;
            }
            port_rt = None;
            (unpublished_tx, unpublished) = idle_watch();
            if let Some(rt) = current {
                let created = crate::intercom::port::Port::new(
                    rt.clone(),
                    crate::intercom::port::PortOrigin::Manager {
                        session_id: session_id.clone(),
                        pi_pid,
                        tx: push_tx.clone(),
                    },
                );
                unpublished = created.disconnected();
                // subscribe() starts with the current value unseen, which
                // would make the first changed() return immediately; mark
                // it seen so only a real unpublish wakes the select.
                let _ = unpublished.borrow_and_update();
                port = Some(created);
                port_rt = Some(rt);
            }
        }
        // An unpublish that landed DURING the previous op is not lost:
        // the in-op select's teardown runs Port::close(), which re-sends
        // the disconnect watch, so the select below observes it.
        enum Wake {
            Shutdown,
            Unpublished,
            Reset,
            Op(Option<IntercomOp>),
        }
        let wake = tokio::select! {
            biased;
            _ = shutdown.changed() => Wake::Shutdown,
            _ = unpublished.changed() => Wake::Unpublished,
            _ = reset.changed() => Wake::Reset,
            op = ops.recv() => Wake::Op(op),
        };
        let op = match wake {
            Wake::Shutdown => break,
            Wake::Op(None) => break,
            Wake::Unpublished => {
                // The session was unpublished remotely. Close the old port
                // before publishing the reset so observing the event fences
                // this transition and the next op uses a fresh, unbound port.
                if let Some(mut old) = port.take() {
                    let _ = old.close().await;
                }
                port_rt = None;
                (unpublished_tx, unpublished) = idle_watch();
                if out
                    .send(encode_event(&EventKind::IntercomReset {}))
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
            Wake::Reset => {
                // The bridge restarted: the port belongs to the dead
                // runtime; the extension re-registers on the fresh port
                // its next op creates. Answer every queued op with a
                // deterministic reset error, in order, after whatever op
                // was in flight has been answered. Idempotent ops may be
                // retried by the extension after re-registering; send may
                // not.
                if let Some(mut old) = port.take() {
                    let _ = old.close().await;
                }
                port_rt = None;
                (unpublished_tx, unpublished) = idle_watch();
                while let Ok(queued) = ops.try_recv() {
                    if out
                        .send(encode_error(
                            &queued.id,
                            E_INTERCOM_RESET,
                            "intercom reset: re-register and retry idempotent ops",
                        ))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                // Publish the reset only after the old port is closed and
                // every pre-reset queued op is fenced. A client that observes
                // this event can immediately register on the fresh runtime.
                if out
                    .send(encode_event(&EventKind::IntercomReset {}))
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
            Wake::Op(Some(op)) => op,
        };
        let Some(port) = port.as_mut() else {
            let _ = out.send(encode_bridge_down(&state, &op.id)).await;
            continue;
        };
        let result = tokio::select! {
            biased;
            _ = shutdown.changed() => {
                // Cancelled mid-op: run the cleanup the op would have
                // done (takeover removals, watcher settle) before dying.
                let _ = port.close().await;
                Err("connection closed".to_string())
            }
            _ = unpublished.changed() => {
                let _ = port.close().await;
                Err("session ownership ended".to_string())
            }
            result = port.handle(&op.req) => result,
        };
        let mut frame = match &result {
            Ok(value) => encode_ok_value(&op.id, value),
            Err(error) => encode_error(&op.id, E_BAD_REQUEST, error),
        };
        if frame.bytes.len() > MAX_FRAME_SIZE as usize {
            frame = encode_error(&op.id, E_INTERNAL, "response exceeds the 4 MiB frame limit");
        }
        if out.send(frame).await.is_err() {
            break;
        }
    }
    // Connection teardown: settle unread deliveries as dropped, but only
    // when the pi session is really gone — a clean shutdown_session, or a
    // dead pi process (the daemon's crash signal). A plain reconnect gap
    // clears conn_id before we run; the session's queue must survive for
    // the re-registration, and the extension reports dropped itself when
    // the session actually changes.
    if let Some(mut port) = port.take() {
        let removed = port.close().await;
        if let Some(id) = removed {
            let gone = {
                let st = state.lock().unwrap();
                match st.sessions.get(&session_id) {
                    Some(entry) => {
                        entry.ended_clean
                            || (entry.pi_pid != 0 && !crate::sys::pid_alive(entry.pi_pid))
                    }
                    None => true,
                }
            };
            if gone {
                if let Some(rt) = port_rt {
                    rt.settle_unread_target(&id, "session closed").await;
                }
            }
        }
    }
    // What the worker answered is still owed to the session: an answer
    // queued behind a push that is being written says, for one, that a
    // message was sent. Let the relay write those, for as long as one frame
    // may take, before it goes.
    drop(out);
    drop(push_tx);
    let clock = state.lock().unwrap().clock.clone();
    tokio::select! {
        biased;
        _ = &mut relay => {}
        _ = clock.sleep("intercom-port-drain", INTERCOM_DRAIN) => relay.abort(),
    }
}

/// The bridge runtime currently published for intercom, if any.
fn current_intercom_rt(state: &Shared) -> Option<crate::intercom::Shared> {
    state.lock().unwrap().intercom_rt.lock().unwrap().clone()
}

/// A success response whose body is the op's JSON result.
fn encode_ok_value(id: &str, body: &serde_json::Value) -> OutFrame {
    OutFrame::plain(Arc::new(encode(&Response {
        v: PROTO_VERSION,
        id: id.to_string(),
        ok: true,
        body,
    })))
}

/// The structured bridge-down error: `disabled` is a bridge that is off on
/// purpose (the harness switch, Windows), anything else is an outage the
/// extension retries.
fn encode_bridge_down(state: &Shared, id: &str) -> OutFrame {
    let (error, supervision) = {
        let st = state.lock().unwrap();
        (st.intercom_error.clone(), st.supervision.clone())
    };
    let message = error
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| "bridge not running".to_string());
    if message == crate::intercom::BRIDGE_ELSEWHERE {
        // The home that had the bridge may be gone. Sessions ask every few
        // seconds while they have no messaging, so asking is the retry.
        let _ = supervision.send(SupervisionRequest {
            reload: false,
            reply: None,
        });
    }
    let disabled = crate::intercom::bridge_off_on_purpose(&message);
    encode_error(
        id,
        if disabled {
            E_INTERCOM_DISABLED
        } else {
            E_INTERCOM_UNAVAILABLE
        },
        &message,
    )
}

/// The running bridge restarts when its configuration changed and also when
/// the mesh identity on disk changed: `mesh init`, `join` and `leave` never
/// touch the configuration file, but the bridge loaded its identity at start.
fn bridge_stale(
    current: &crate::intercom::Running,
    fresh: &crate::intercom::config::Config,
) -> bool {
    if current.config() != fresh {
        return true;
    }
    mesh_identity_changed(current, &fresh.state_dir)
}

fn mesh_identity_changed(current: &crate::intercom::Running, state_dir: &std::path::Path) -> bool {
    current.runtime.mesh_identity_changed(state_dir)
}
/// Makes the bridge's Supervised-only capabilities match the leases held
/// now, and describes the bridge for a lease holder. Becoming Supervised
/// rereads the configuration: a bridge that failed at boot, or one whose
/// configuration changed since (enrollment, `service install`), restarts.
async fn apply_supervision(
    state: &Shared,
    running: &mut Option<crate::intercom::Running>,
    bridge_error: &mut Option<String>,
) -> String {
    let (leased, home, clock) = {
        let st = state.lock().unwrap();
        (
            st.conns.values().any(|conn| conn.supervisor),
            st.home.clone(),
            st.clock.clone(),
        )
    };
    if leased && !running.as_ref().is_some_and(|running| running.supervised()) {
        let fresh = crate::intercom::bridge_config(&home);
        let stale = match (running.as_ref(), &fresh) {
            (Some(current), Ok(config)) => bridge_stale(current, config),
            (None, _) => true,
            (Some(_), Err(_)) => false,
        };
        if stale {
            if let Some(current) = running.take() {
                crate::intercom::carry_dedup(current.shutdown_for_handover().await);
            }
            (*running, *bridge_error) = start_bridge(&home, clock).await;
        }
    }
    let Some(running) = running.as_mut() else {
        if bridge_error
            .as_deref()
            .is_some_and(crate::intercom::bridge_off_on_purpose)
        {
            return "disabled".into();
        }
        return format!(
            "unavailable: {}",
            bridge_error.as_deref().unwrap_or("not running")
        );
    };
    if leased {
        running.supervise().await;
    } else {
        running.unsupervise().await;
    }
    if running.supervised() {
        "supervised".into()
    } else {
        "self-managed".into()
    }
}

fn handle_upgrade(state: &Shared, conn_id: u64) -> Result<UpgradeOk, ProtoError> {
    let st = state.lock().unwrap();
    if let Some(h) = st.conns.get(&conn_id) {
        if h.kind != ClientKind::Cli {
            return Err(ProtoError::new(
                E_FORBIDDEN,
                "upgrade is a cli-only operation",
            ));
        }
    }
    if st.shutdown {
        return Err(ProtoError::new(E_INTERNAL, SHUTTING_DOWN));
    }
    #[cfg(windows)]
    {
        let _ = state;
        Err(ProtoError::new(
            E_INTERNAL,
            "in-place upgrade is not supported on Windows; restart the manager after replacing the binary",
        ))
    }
    #[cfg(unix)]
    {
        let generation = st.generation;
        drop(st);
        if !crate::handover::request(state, "cli") {
            return Err(ProtoError::new(
                E_INTERNAL,
                "an upgrade is already in progress",
            ));
        }
        Ok(UpgradeOk {
            from_version: crate::VERSION.to_string(),
            generation,
        })
    }
}

fn handle_shutdown(state: &Shared, conn_id: u64) -> Result<UnitOk, ProtoError> {
    let mut st = state.lock().unwrap();
    // §3.3 marks shutdown as a cli message.
    if let Some(h) = st.conns.get(&conn_id) {
        if h.kind != ClientKind::Cli {
            return Err(ProtoError::new(
                E_FORBIDDEN,
                "shutdown is a cli-only operation",
            ));
        }
    }
    // §3.3: same graceful shutdown as the zero-connection path (§3.2).
    st.shutdown = true;
    st.shutdown_notify.notify_one();
    Ok(UnitOk {})
}

// ---------------------------------------------------------------------------
// Background tasks: output fanout, exit watch
// ---------------------------------------------------------------------------

/// Forward tee'd output chunks to watching connections as `output` events
/// (§3.3: output events only after watch).
/// Start (or restart) a task's tee pumps and output fanout from the
/// descriptors in its entry. A pipe already at EOF (None) is skipped.
pub fn start_task_io(state: &Shared, task_id: &str) {
    start_task_io_with_tee(state, task_id, task::start_tee);
}

// Keep tee creation at a narrow seam so tests can force a real pump read
// before the factory returns, without a global scheduling hook.
fn start_task_io_with_tee(
    state: &Shared,
    task_id: &str,
    start_tee: impl FnOnce(
        Option<task::TeeSource>,
        Option<task::TeeSource>,
        Arc<Mutex<task::OutputState>>,
        Option<std::fs::File>,
        mpsc::Sender<task::OutputChunk>,
        tokio::sync::watch::Receiver<bool>,
    ) -> std::io::Result<task::Tee>,
) {
    let mut st = state.lock().unwrap();
    let park = st.park_tx.subscribe();
    let Some(e) = st.registry.tasks.get_mut(task_id) else {
        return;
    };
    let (stdout, stderr) = (e.stdout_fd.take(), e.stderr_fd.take());
    let mirror = task::open_output_files(std::path::Path::new(&e.record.output_path))
        .ok()
        .map(|(_, err)| err);
    let (tx, rx) = tokio::sync::mpsc::channel(task::CHUNK_CHANNEL_CAP);
    // Snapshot before starting any pump: a new read must belong only to
    // the chunk channel, never also to this file carry.
    // What reached the file but not the watchers: after a park, the
    // incomplete UTF-8 tail the fanout held back. It is completed by the
    // next bytes, so the restarted fanout begins with it.
    let delivered = e.delivered_cursor;
    if let Some(monitor) = e.monitor.as_mut() {
        if monitor.cursor() != delivered {
            *monitor = crate::monitor::MonitorState::new(delivered);
        }
    }
    let total = e.output.lock().unwrap().total_size;
    let carry = if total > delivered {
        let want = (total - delivered).min(MAX_OUTPUT_READ) as usize;
        task::read_file_range(std::path::Path::new(&e.record.output_path), delivered, want)
            .map(|(b, _)| b)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    match start_tee(stdout, stderr, e.output.clone(), mirror, tx, park.clone()) {
        Ok(tee) => e.tee = Some(tee),
        Err(err) => {
            let home = st.home.clone();
            lifecycle::log_line(&home, &format!("tee {task_id}: {err}"));
            return;
        }
    }
    let tid = task_id.to_string();
    let state2 = state.clone();
    e.fanout = Some(tokio::spawn(run_output_fanout(
        state2, tid, rx, delivered, carry, park,
    )));
}

/// Push a task's output chunks to its watchers as `output` events.
///
/// Pipe reads split UTF-8 sequences arbitrarily. An incomplete trailing
/// sequence is held back and prepended to the next read, so events never
/// carry U+FFFD for valid text; `next_cursor` points at the first byte not
/// yet sent (`delivered_cursor`). The remainder is flushed at EOF, but kept
/// back when the pumps were parked: it is completed by the bytes that
/// follow once reading resumes.
async fn run_output_fanout(
    state: Shared,
    tid: String,
    mut rx: tokio::sync::mpsc::Receiver<task::OutputChunk>,
    delivered: u64,
    carry: Vec<u8>,
    park: tokio::sync::watch::Receiver<bool>,
) {
    let mut last_cursor = delivered + carry.len() as u64;
    let mut carry = carry;
    let monitor = state
        .lock()
        .unwrap()
        .registry
        .tasks
        .get(&tid)
        .is_some_and(|e| e.monitor.is_some());
    // Delay the first tick: tokio::interval fires immediately, which would
    // emit progress for a complete-but-not-yet-EOF tail on short commands.
    let mut progress = tokio::time::interval_at(
        tokio::time::Instant::now() + crate::monitor::PROGRESS_INTERVAL,
        crate::monitor::PROGRESS_INTERVAL,
    );
    progress.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let received = tokio::select! {
            chunk = rx.recv() => chunk,
            _ = progress.tick(), if monitor => {
                emit_monitor_output(&state, &tid, None, false, last_cursor, None);
                continue;
            }
        };
        let (bytes, next_cursor) = match received {
            Some(c) => {
                last_cursor = c.next_cursor;
                let mut data = std::mem::take(&mut carry);
                data.extend_from_slice(&c.bytes);
                let n = task::utf8_chunk_len(&data, usize::MAX, CHUNK_JSON_BUDGET, true);
                carry = data.split_off(n);
                (data, c.next_cursor - carry.len() as u64)
            }
            None if !carry.is_empty() && !*park.borrow() => {
                (std::mem::take(&mut carry), last_cursor)
            }
            None => {
                if !*park.borrow() {
                    emit_monitor_output(&state, &tid, None, true, last_cursor, None);
                }
                break;
            }
        };
        let mut offset = 0;
        let start = next_cursor - bytes.len() as u64;
        while offset < bytes.len() {
            let remaining = &bytes[offset..];
            let n = if monitor {
                task::utf8_chunk_len(remaining, 4096, CHUNK_JSON_BUDGET, false).max(1)
            } else {
                remaining.len()
            };
            offset += n;
            emit_monitor_output(
                &state,
                &tid,
                Some(&bytes[offset - n..offset]),
                false,
                last_cursor,
                Some(start + offset as u64),
            );
        }
    }
}

/// Queue bytes and their logical records under the same lock as watch replay.
/// Empty-chunk progress/EOF events do not advance the raw-byte cursor.
fn emit_monitor_output(
    state: &Shared,
    tid: &str,
    bytes: Option<&[u8]>,
    eof: bool,
    output_size: u64,
    next_cursor: Option<u64>,
) {
    let mut st = state.lock().unwrap();
    let Some(e) = st.registry.tasks.get_mut(tid) else {
        return;
    };
    e.record.output_size = e.record.output_size.max(output_size);
    let from = e.delivered_cursor;
    if let Some(cursor) = next_cursor {
        e.delivered_cursor = cursor;
    }
    let cursor = e.delivered_cursor;
    let records = e.monitor.as_mut().and_then(|m| {
        // History eviction must never disable fresh live metadata. A chunk
        // starting in an inherited unknown line still falls back as a unit.
        let available = m.available(from);
        let records = match bytes {
            Some(bytes) => m.push(bytes, now_ms()),
            None if eof => m.finish(now_ms()),
            None => m.progress(now_ms()),
        };
        available.then_some(records)
    });
    if bytes.is_none() && records.as_ref().is_none_or(Vec::is_empty) {
        return;
    }
    let watchers: Vec<_> = e.watchers.iter().copied().collect();
    let ev = encode_event_bytes(&EventKind::Output {
        task_id: tid.to_string(),
        chunk: String::from_utf8_lossy(bytes.unwrap_or_default()).into_owned(),
        next_cursor: cursor,
        monitor_records: records,
        monitor_records_dropped: None,
    });
    for cid in watchers {
        if let Some(h) = st.conns.get(&cid) {
            let _ = h.tx.try_send(OutFrame::output(ev.clone(), tid, cursor));
        }
    }
}

/// How a task's process ended, as far as we could observe it.
#[derive(Clone, Copy)]
struct Outcome {
    code: Option<i32>,
    signal: Option<i32>,
    /// Only the runner's status line carries it (see `crate::runner`).
    usage: Option<crate::runner::Usage>,
}

impl Outcome {
    /// The runner's own wait status: it wrote no report, so no usage.
    fn of(status: Option<std::process::ExitStatus>) -> Self {
        #[cfg(unix)]
        {
            Outcome {
                code: status.and_then(|s| s.code()),
                signal: status.and_then(|s| s.signal()),
                usage: None,
            }
        }
        #[cfg(windows)]
        {
            let code = status.and_then(|s| s.code());
            match code {
                Some(c) if c == 128 + task::SIGTERM => Outcome {
                    code: None,
                    signal: Some(task::SIGTERM),
                    usage: None,
                },
                Some(c) if c == 128 + task::SIGKILL => Outcome {
                    code: None,
                    signal: Some(task::SIGKILL),
                    usage: None,
                },
                other => Outcome {
                    code: other,
                    signal: None,
                    usage: None,
                },
            }
        }
    }

    fn reported(r: &crate::runner::Reported) -> Self {
        Outcome {
            code: r.code,
            signal: r.signal,
            usage: r.usage,
        }
    }
}

fn normalize_killed_outcome(kill_requested: bool, outcome: Outcome) -> Outcome {
    if !kill_requested || outcome.signal.is_some() {
        return outcome;
    }
    match outcome.code {
        Some(code) if code == 128 + task::SIGTERM => Outcome {
            code: None,
            signal: Some(task::SIGTERM),
            ..outcome
        },
        Some(code) if code == 128 + task::SIGKILL => Outcome {
            code: None,
            signal: Some(task::SIGKILL),
            ..outcome
        },
        _ => outcome,
    }
}

/// What may be left of the task's process group once its command ended.
enum Leftover {
    /// Nothing: the runner saw an empty group.
    None,
    /// Descendants remain; the runner guards them and its exit means empty.
    Guarded,
    /// Unknown (the runner died without reporting): probe the group.
    Probe,
}

enum FirstSeen {
    Report(Option<crate::runner::Reported>),
    RunnerExit(Option<std::process::ExitStatus>),
}

/// Read the runner's status line (see `crate::runner`). `line` keeps a
/// partial read across calls. None at EOF without a well-formed line.
async fn read_status_line(
    rx: &mut task::StatusRx,
    line: &mut Vec<u8>,
) -> Option<crate::runner::Reported> {
    use tokio::io::AsyncReadExt;
    let mut buf = [0u8; 64];
    loop {
        if let Some(i) = line.iter().position(|b| *b == b'\n') {
            return crate::runner::parse_status(std::str::from_utf8(&line[..i]).ok()?);
        }
        match rx.read(&mut buf).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => line.extend_from_slice(&buf[..n]),
        }
    }
}

/// Await the task's end (or the hard timeout), then finalize the record.
///
/// The runner reports the command's real status on its status pipe, and its
/// own exit means its process group is empty (§3.4). Without a report (the
/// runner was SIGKILLed with its group, e.g. after a stop grace or the
/// timeout), the runner's wait status stands in: it died of the same
/// signal as the group.
///
/// The watch resumes from the entry (`exit_phase`, runner, status pipe,
/// partial status line) and, when parked, puts all of it back there.
/// Kill a task that still looks like Git Bash start-up (MSYS runtime race,
/// see `shellstart`): no output and nothing but the shell in its job for
/// `START_HANG_AFTER_MS`. A silent builtin-only command is the same shape,
/// so the watch can kill one; the job has no signal that the shell has
/// begun the command. Ends with the task's start-up; a daemon upgrade
/// drops it (the next daemon does not re-arm it).
#[cfg(windows)]
async fn watch_shell_start(state: Shared, tid: String, pid: u32) {
    use crate::shellstart::{serialize::phase, HangVerdict, HangWatch};
    let mut watch = HangWatch::default();
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let output_size = {
            let st = state.lock().unwrap();
            match st.registry.tasks.get(&tid) {
                Some(e) if e.record.status == TaskStatus::Running && e.kill_reason.is_none() => {
                    e.output.lock().unwrap().total_size
                }
                _ => return,
            }
        };
        match watch.observe(now_ms(), output_size, phase(pid)) {
            HangVerdict::Wait => {}
            HangVerdict::Done => return,
            HangVerdict::Hung => {
                {
                    let mut st = state.lock().unwrap();
                    let home = st.home.clone();
                    if let Some(e) = st.registry.tasks.get_mut(&tid) {
                        e.request_kill(crate::shellstart::SHELL_START_HUNG);
                    }
                    lifecycle::log_line(
                        &home,
                        &format!("task {tid}: shell start-up hung; killing"),
                    );
                }
                kill_group_hard(pid).await;
                return;
            }
        }
    }
}

pub fn spawn_exit_watch(state: &Shared, task_id: &str) {
    let handle = tokio::spawn(run_exit_watch(state.clone(), task_id.to_string()));
    if let Some(e) = state.lock().unwrap().registry.tasks.get_mut(task_id) {
        e.exit_watch = Some(handle);
    }
}

enum Parked {
    Yes,
}

async fn run_exit_watch(state: Shared, tid: String) {
    let (runner, status_rx, line, phase, pid, deadline, timed_out, mut park) = {
        let mut st = state.lock().unwrap();
        let park = st.park_tx.subscribe();
        match st.registry.tasks.get_mut(&tid) {
            Some(e) => (
                e.child.take(),
                e.status_rx.take(),
                std::mem::take(&mut e.status_partial),
                e.exit_phase,
                e.record.pid,
                e.timeout_deadline_ms,
                e.timed_out,
                park,
            ),
            None => return,
        }
    };
    let Some(mut runner) = runner else { return };
    let mut line = line;
    // Put everything back for whoever resumes the watch.
    let put_back = |runner: task::RunnerProc, status_rx: Option<task::StatusRx>, line: Vec<u8>| {
        if let Some(e) = state.lock().unwrap().registry.tasks.get_mut(&tid) {
            e.child = Some(runner);
            e.status_rx = status_rx;
            e.status_partial = line;
        }
    };
    if phase == registry::ExitPhase::AwaitReport {
        let Some(mut status_rx) = status_rx else {
            return;
        };
        let first = {
            let timeout_left = deadline.map(|d| d.saturating_sub(now_ms()));
            let timeout = async {
                match (timeout_left, timed_out) {
                    (Some(ms), false) => tokio::time::sleep(Duration::from_millis(ms)).await,
                    _ => std::future::pending().await,
                }
            };
            tokio::pin!(timeout);
            let mut timed_out = timed_out;
            loop {
                let wait = runner.wait();
                tokio::pin!(wait);
                let report = read_status_line(&mut status_rx, &mut line);
                tokio::pin!(report);
                tokio::select! {
                    biased;
                    _ = task::parked(&mut park) => break Err(Parked::Yes),
                    r = &mut report => break Ok(FirstSeen::Report(r)),
                    s = &mut wait => break Ok(FirstSeen::RunnerExit(s)),
                    _ = &mut timeout, if !timed_out => {
                        // §3.3: timeout_ms is a hard kill ceiling.
                        timed_out = true;
                        {
                            let mut st = state.lock().unwrap();
                            if let Some(e) = st.registry.tasks.get_mut(&tid) {
                                e.timed_out = true;
                                if e.record.status == TaskStatus::Running {
                                    e.request_kill(end_reason::TIMEOUT);
                                }
                            }
                        }
                        kill_group_hard(pid).await;
                    }
                }
            }
        };
        let first = match first {
            Ok(f) => f,
            Err(Parked::Yes) => {
                put_back(runner, Some(status_rx), line);
                return;
            }
        };
        match first {
            FirstSeen::Report(Some(r)) => {
                let outcome = Outcome::reported(&r);
                let leftover = if r.linger {
                    Leftover::Guarded
                } else {
                    Leftover::None
                };
                wait_tee_drained(&state, &tid, !r.linger).await;
                finalize_exit(&state, &tid, outcome, leftover);
                set_exit_phase(&state, &tid, registry::ExitPhase::AwaitRunnerExit);
            }
            FirstSeen::Report(None) => {
                let s = runner.wait().await;
                wait_tee_drained(&state, &tid, false).await;
                finalize_exit(&state, &tid, Outcome::of(s), Leftover::Probe);
                set_exit_phase(&state, &tid, registry::ExitPhase::Done);
                return;
            }
            FirstSeen::RunnerExit(s) => {
                // A report written just before the runner exited may still
                // be in the pipe; the write end is closed now, so this ends.
                match read_status_line(&mut status_rx, &mut line).await {
                    Some(r) => {
                        let leftover = if r.linger {
                            Leftover::Probe
                        } else {
                            Leftover::None
                        };
                        wait_tee_drained(&state, &tid, !r.linger).await;
                        finalize_exit(&state, &tid, Outcome::reported(&r), leftover);
                    }
                    None => {
                        wait_tee_drained(&state, &tid, false).await;
                        finalize_exit(&state, &tid, Outcome::of(s), Leftover::Probe)
                    }
                }
                set_exit_phase(&state, &tid, registry::ExitPhase::Done);
                return;
            }
        }
    }
    // AwaitRunnerExit: the runner exits once its group is empty (a guardian)
    // or right away; either way it is reaped here.
    tokio::select! {
        biased;
        _ = task::parked(&mut park) => {
            put_back(runner, None, Vec::new());
            return;
        }
        _ = runner.wait() => {}
    }
    if let Some(e) = state.lock().unwrap().registry.tasks.get_mut(&tid) {
        e.group_lingering = false;
        e.exit_phase = registry::ExitPhase::Done;
        #[cfg(windows)]
        crate::sys::drop_job(e.record.pid, e.job_generation);
    }
}

fn set_exit_phase(state: &Shared, tid: &str, phase: registry::ExitPhase) {
    if let Some(e) = state.lock().unwrap().registry.tasks.get_mut(tid) {
        e.exit_phase = phase;
    }
}

/// The record's terminal `output_size` is snapshotted at finalize, so the
/// tee pumps must drain the command's last output first. EOF arrives
/// moments after the runner (and any leftover) closes its inherited write
/// ends. A parked pump (in-place upgrade) has finished too, so it never waits.
///
/// `alone`: the runner reported an empty group, so EOF should come; wait for
/// it rather than for a quiet spell (a pump behind a busy runtime or a full
/// fanout channel went quiet for over 50 ms on CI and lost the last 48 KiB).
/// Capped at 2 s: a process that left the group (`setsid`) can hold a write
/// end forever, and then the snapshot misses whatever it writes after the
/// cap. The output file still gets it; the startup scan and `inspect` read
/// the size from the file.
///
/// Otherwise a leftover may keep the pipes open for good, so the wait also
/// ends once output goes quiet (~50 ms), capped at 500 ms: a stuck pump must
/// not delay the exit event.
async fn wait_tee_drained(state: &Shared, tid: &str, alone: bool) {
    let (rounds, quiet_rounds) = if alone { (400, u32::MAX) } else { (100, 10) };
    let mut last = u64::MAX;
    let mut quiet = 0u32;
    for _ in 0..rounds {
        let size = {
            let st = state.lock().unwrap();
            let Some(e) = st.registry.tasks.get(tid) else {
                return;
            };
            match &e.tee {
                Some(t) if !(t.stdout.is_finished() && t.stderr.is_finished()) => {
                    e.output.lock().unwrap().total_size
                }
                _ if e.fanout.as_ref().is_some_and(|f| !f.is_finished()) => {
                    e.output.lock().unwrap().total_size
                }
                _ => return,
            }
        };
        quiet = if size == last { quiet + 1 } else { 0 };
        if quiet >= quiet_rounds {
            return;
        }
        last = size;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Runner microseconds to the record's milliseconds. Round up so a
/// sub-millisecond measurement is 1 ms rather than 0: `Some(0)` still
/// counts as measured in `stats` and would drag `avg_cores` toward 0.
fn usage_ms(us: u64) -> u64 {
    us.div_ceil(1000)
}

/// Map an observed exit to a terminal status, persist the record, wake
/// `wait`ers, and push `task_exited` to the owning session (§3.3/§3.4).
fn finalize_exit(state: &Shared, task_id: &str, outcome: Outcome, leftover: Leftover) {
    let mut lingering: Option<(u32, u64)> = None;
    let (sid, event) = {
        let mut st = state.lock().unwrap();
        let home = st.home.clone();
        let Some(entry) = st.registry.tasks.get_mut(task_id) else {
            return;
        };
        #[cfg(windows)]
        let job_pid = entry.record.pid;
        #[cfg(windows)]
        let job_generation = entry.job_generation;
        if entry.record.status.is_terminal() {
            return; // already finalized (e.g. shutdown force-pass)
        }
        let Outcome {
            code,
            signal,
            usage,
        } = normalize_killed_outcome(entry.kill_requested, outcome);
        let now = now_ms();
        entry.record.exit_code = code;
        if let Some(u) = usage {
            entry.record.cpu_user_ms = Some(usage_ms(u.cpu_user_us));
            entry.record.cpu_sys_ms = Some(usage_ms(u.cpu_sys_us));
            entry.record.max_rss_kb = Some(u.max_rss_kb);
        }
        entry.record.signal = signal.map(signal_name);
        entry.record.ended_at = Some(now);
        entry.record.output_size = entry.output.lock().unwrap().total_size;
        entry.record.status = registry::terminal_status(entry.kill_requested, code, signal);
        entry.record.live_cpu_user_ms = None;
        entry.record.live_cpu_sys_ms = None;
        entry.record.live_cpu_percent = None;
        entry.record.live_cpu_sampled_at = None;
        entry.record.live_cpu_stale = false;
        entry.record.live_rss_kb = None;
        // Why it ended: our kill's reason; otherwise a natural exit.
        entry.record.end_reason = Some(
            entry
                .kill_reason
                .clone()
                .unwrap_or_else(|| end_reason::EXITED.to_string()),
        );
        // Likely Git Bash start-up crash (MSYS runtime race, see
        // `shellstart`): crash status, MSYS marker, and a short tail.
        // A nested shell can look the same after side effects.
        #[cfg(windows)]
        if entry.kill_reason.is_none()
            && crate::sys::task_shell().kind == crate::sys::ShellKind::Posix
        {
            let out = entry.output.lock().unwrap();
            let skip = out
                .ring
                .len()
                .saturating_sub(crate::shellstart::MAX_STARTUP_FAILURE_OUTPUT as usize);
            let tail = out.ring.slice(skip, out.ring.len() - skip);
            if crate::shellstart::is_startup_crash(code, out.total_size, &tail) {
                entry.record.end_reason = Some(crate::shellstart::SHELL_START_FAILED.to_string());
            }
        }
        if let Err(e) = registry::persist_record(&home, &entry.record) {
            lifecycle::log_line(
                &home,
                &format!("persist {} failed: {e}", entry.record.task_id),
            );
        }
        // Release the 64 KiB output ring buffer now that the task has exited and
        // flushed to disk (`handle_output` falls back cleanly to the output file).
        entry.output.lock().unwrap().ring.release();
        // The command is gone; descendants it backgrounded may not be.
        let pgid = entry.record.pid;
        match leftover {
            Leftover::None => {
                #[cfg(windows)]
                crate::sys::drop_job(job_pid, job_generation);
            }
            Leftover::Guarded => entry.group_lingering = true,
            Leftover::Probe => {
                if crate::sys::group_has_others(pgid) {
                    entry.group_lingering = true;
                    lingering = Some((pgid, entry.job_generation));
                } else {
                    #[cfg(windows)]
                    crate::sys::drop_job(job_pid, job_generation);
                }
            }
        }
        let event = EventKind::TaskExited {
            task_id: task_id.to_string(),
            exit_code: code,
            signal: entry.record.signal.clone(),
            duration_ms: now.saturating_sub(entry.record.started_at),
            output_path: entry.record.output_path.clone(),
            output_size: entry.record.output_size,
            ts: now,
            end_reason: entry.record.end_reason.clone(),
        };
        // The events.jsonl line goes first, still under the state lock: once
        // anyone can see the task as finished (`wait`, `list`), `task.exit`
        // is on disk, ahead of whatever that observer does next.
        let sid = entry.record.session_id.clone();
        log_task_exit(&home, &sid, &event, &entry.record);
        let _ = entry.status_tx.send(entry.record.status);
        // Notify the load scheduler AFTER the task is terminal so
        // drain_load_queue immediately sees the freed shell slot.
        st.load_notify.notify_one();
        (sid, event)
    };
    if let Some((pgid, generation)) = lingering {
        spawn_group_watcher(state, task_id, pgid, generation);
    }
    send_event_to_session(state, &sid, event);
}

/// events.jsonl `task.exit` from a task_exited event, plus the record's
/// resource usage when the runner reported it (absent keys otherwise).
fn log_task_exit(home: &std::path::Path, sid: &str, ev: &EventKind, rec: &TaskRecord) {
    if let EventKind::TaskExited {
        task_id,
        exit_code,
        signal,
        duration_ms,
        end_reason,
        ..
    } = ev
    {
        let mut fields = serde_json::json!({
            "exit_code": exit_code,
            "signal": signal,
            "end_reason": end_reason,
            "duration_ms": duration_ms,
        });
        for (k, v) in [
            ("cpu_user_ms", rec.cpu_user_ms),
            ("cpu_sys_ms", rec.cpu_sys_ms),
            ("max_rss_kb", rec.max_rss_kb),
        ] {
            if let Some(v) = v {
                fields[k] = v.into();
            }
        }
        crate::events::emit(home, Some(sid), "task.exit", Some(task_id), fields);
    }
}

// ---------------------------------------------------------------------------
// Graceful shutdown (§3.2)
// ---------------------------------------------------------------------------

/// Re-probe every leftover group (`TaskEntry::refresh_lingering`). Returns
/// whether any still lingers.
fn refresh_lingering_groups(state: &Shared) -> bool {
    let mut st = state.lock().unwrap();
    let mut any = false;
    for e in st.registry.tasks.values_mut() {
        any |= e.refresh_lingering();
    }
    any
}

async fn graceful_shutdown(state: &Shared) {
    let home = state.lock().unwrap().home.clone();
    lifecycle::log_line(&home, "graceful shutdown: terminating running tasks");

    // 0) Look at leftover groups as they are now, not as the last group
    //    poll saw them: a group that has emptied needs no SIGTERM and must
    //    not hold shutdown in the grace (under the manual test clock the
    //    poll never runs unstepped, so a stale flag would hold it forever).
    //    Right after its leader is reaped, `kill(-pgid, 0)` can answer EPERM
    //    for a moment (macOS, seen under load), so a group that still looks
    //    alive gets a second probe after a short real-time pause.
    if refresh_lingering_groups(state) {
        tokio::time::sleep(Duration::from_millis(20)).await;
        refresh_lingering_groups(state);
    }

    // 1) SIGTERM every process group that may have members: running tasks,
    //    and finished tasks whose leader left descendants behind (§3.2).
    let (pids, running): (Vec<u32>, usize) = {
        let mut st = state.lock().unwrap();
        let mut running = 0;
        let pids = st
            .registry
            .tasks
            .values_mut()
            .filter(|e| e.owns_live_group())
            .map(|e| {
                if e.record.status == TaskStatus::Running {
                    e.request_kill(end_reason::MANAGER_SHUTDOWN); // disk says `killed` (§3.2)
                    running += 1;
                }
                e.record.pid
            })
            .collect();
        (pids, running)
    };
    for pid in &pids {
        let _ = task::signal_group(*pid, task::SIGTERM);
    }
    if !pids.is_empty() {
        // 2) 2s grace, then SIGKILL every group that may still have members,
        //    even if its leader already died (SIGTERM-ignoring descendants).
        let clock = state.lock().unwrap().clock.clone();
        clock.sleep("shutdown-grace", KILL_GRACE).await;
        // A group that emptied during the grace is no longer ours to signal.
        refresh_lingering_groups(state);
        let survivors: Vec<u32> = {
            state
                .lock()
                .unwrap()
                .registry
                .tasks
                .values()
                .filter(|e| e.owns_live_group())
                .map(|e| e.record.pid)
                .collect()
        };
        for pid in survivors {
            kill_group_hard(pid).await;
        }
        // Let exit watchers observe and persist.
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    // 3) Force-finalize anything still marked running (safety net), with
    //    end_reason "manager-shutdown" (also in manager.log below).
    {
        let mut st = state.lock().unwrap();
        let home = st.home.clone();
        let now = now_ms();
        for e in st.registry.tasks.values_mut() {
            if e.record.status == TaskStatus::Running {
                e.record.status = TaskStatus::Killed;
                e.record.live_cpu_user_ms = None;
                e.record.live_cpu_sys_ms = None;
                e.record.live_cpu_percent = None;
                e.record.live_cpu_sampled_at = None;
                e.record.live_cpu_stale = false;
                e.record.live_rss_kb = None;
                e.record.ended_at = Some(now);
                e.record.output_size = e.output.lock().unwrap().total_size;
                e.record.end_reason = Some(
                    e.kill_reason
                        .clone()
                        .unwrap_or_else(|| end_reason::MANAGER_SHUTDOWN.to_string()),
                );
                if let Err(err) = registry::persist_record(&home, &e.record) {
                    lifecycle::log_line(
                        &home,
                        &format!("persist {} failed: {err}", e.record.task_id),
                    );
                }
                let ev = EventKind::TaskExited {
                    task_id: e.record.task_id.clone(),
                    exit_code: None,
                    signal: None,
                    duration_ms: now.saturating_sub(e.record.started_at),
                    output_path: e.record.output_path.clone(),
                    output_size: e.record.output_size,
                    ts: now,
                    end_reason: e.record.end_reason.clone(),
                };
                log_task_exit(&home, &e.record.session_id, &ev, &e.record);
                let _ = e.status_tx.send(TaskStatus::Killed);
            }
        }
    }
    if running > 0 {
        lifecycle::log_line(
            &home,
            &format!("killed {running} task(s) (reason: manager_shutdown)"),
        );
    }
    if pids.len() > running {
        lifecycle::log_line(
            &home,
            &format!(
                "killed {} leftover process group(s) of finished tasks (reason: manager_shutdown)",
                pids.len() - running
            ),
        );
    }
    // Let pending responses (e.g. the shutdown ack) flush to clients.
    tokio::time::sleep(Duration::from_millis(250)).await;
    // 4) Remove socket/pid files and exit (§3.2).
    let _ = lifecycle::cleanup_stale_files(&home);
    crate::events::emit(
        &home,
        None,
        "daemon.shutdown",
        None,
        serde_json::json!({ "pid": std::process::id(), "killed_tasks": running }),
    );
    lifecycle::log_line(&home, "shutdown complete");
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_id_validation() {
        assert!(valid_session_id("abc-DEF_123.x"));
        assert!(!valid_session_id(""));
        assert!(!valid_session_id("../escape"));
        assert!(!valid_session_id("a/b"));
        assert!(!valid_session_id("a b"));
        assert!(!valid_session_id(&"x".repeat(200)));
    }

    #[test]
    fn sub_millisecond_cpu_rounds_up_to_one_ms() {
        assert_eq!(usage_ms(0), 0);
        assert_eq!(usage_ms(1), 1);
        assert_eq!(usage_ms(999), 1);
        assert_eq!(usage_ms(1000), 1);
        assert_eq!(usage_ms(1001), 2);
    }

    #[test]
    fn killed_shell_exit_code_143_is_reported_as_sigterm() {
        let outcome = normalize_killed_outcome(
            true,
            Outcome {
                code: Some(143),
                signal: None,
                usage: None,
            },
        );
        assert_eq!(outcome.code, None);
        assert_eq!(outcome.signal, Some(task::SIGTERM));
    }

    /// A Ctrl-C registration error must not complete the shutdown branch, and
    /// the next accepted connection must not poll that future again.
    #[tokio::test]
    async fn ctrl_c_registration_error_survives_the_next_connection() {
        use std::future::Future;
        use std::pin::Pin;
        use std::task::{Context, Poll};

        struct OnceErr {
            polled: bool,
        }
        impl Future for OnceErr {
            type Output = std::io::Result<()>;
            fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
                assert!(!self.polled, "ctrl-c future polled after it completed");
                self.polled = true;
                Poll::Ready(Err(std::io::Error::other(
                    "ctrl-c handler already registered",
                )))
            }
        }

        let home = std::env::temp_dir().join(format!("pi-famulus-ctrlc-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&home);
        let ctrl = super::ctrl_c_or_pending(&home, OnceErr { polled: false });
        tokio::pin!(ctrl);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<&'static str>(2);
        tx.try_send("conn").unwrap();
        let mut accepted = 0u32;
        for _ in 0..4 {
            tokio::select! {
                biased;
                _ = &mut ctrl => panic!("registration failure must not shut the daemon down"),
                msg = rx.recv() => {
                    assert_eq!(msg, Some("conn"));
                    accepted += 1;
                    if accepted == 1 {
                        tx.try_send("conn").unwrap();
                    } else {
                        break;
                    }
                }
            }
        }
        assert_eq!(accepted, 2);
        let _ = std::fs::remove_dir_all(&home);
    }

    fn sample_shell(home: &std::path::Path, task_id: &str, pid: u32, queued: bool) -> TaskRecord {
        TaskRecord {
            task_id: task_id.into(),
            session_id: "sess".into(),
            kind: TaskKind::Shell,
            command: "sleep 30".into(),
            cwd: "/tmp".into(),
            pid,
            status: TaskStatus::Running,
            exit_code: None,
            signal: None,
            started_at: 1,
            ended_at: None,
            output_path: registry::task_output_path(home, "sess", task_id)
                .to_string_lossy()
                .into_owned(),
            output_size: 0,
            origin: None,
            backgrounded_at: None,
            end_reason: None,
            cpu_user_ms: None,
            cpu_sys_ms: None,
            max_rss_kb: None,
            live_cpu_user_ms: None,
            live_cpu_sys_ms: None,
            live_cpu_percent: None,
            live_cpu_sampled_at: None,
            live_cpu_stale: false,
            live_rss_kb: None,
            label: None,
            nice: 0,
            queued,
            queue_ms: None,
            script_lease: None,
        }
    }

    #[test]
    fn auto_renice_drops_already_running_shells_when_load_rises() {
        let home = std::env::temp_dir().join(format!(
            "pi-famulus-renice-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::create_dir_all(&home);
        std::fs::write(home.join("config.json"), r#"{"maxLoad":1}"#).unwrap();
        let prev_load = std::env::var("PI_FAMULUS_TEST_LOAD").ok();
        let prev_ncpu = std::env::var("PI_FAMULUS_TEST_NCPU").ok();
        struct RestoreEnv(Option<String>, Option<String>);
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                match self.0.take() {
                    Some(v) => std::env::set_var("PI_FAMULUS_TEST_LOAD", v),
                    None => std::env::remove_var("PI_FAMULUS_TEST_LOAD"),
                }
                match self.1.take() {
                    Some(v) => std::env::set_var("PI_FAMULUS_TEST_NCPU", v),
                    None => std::env::remove_var("PI_FAMULUS_TEST_NCPU"),
                }
            }
        }
        let _restore = RestoreEnv(prev_load, prev_ncpu);
        std::env::set_var("PI_FAMULUS_TEST_LOAD", "10");
        std::env::set_var("PI_FAMULUS_TEST_NCPU", "1");
        let state = std::sync::Arc::new(Mutex::new(DaemonState::new(
            home.clone(),
            Registry::new(home.clone()),
            false,
        )));
        let mut child = spawn_dummy_pgrp();
        let pid = child.id();
        let rec = sample_shell(&home, "sh_renice", pid, false);
        {
            let mut st = state.lock().unwrap();
            let output = std::sync::Arc::new(Mutex::new(task::OutputState::new(None, 0)));
            st.registry
                .tasks
                .insert(rec.task_id.clone(), TaskEntry::bare(rec, output));
        }
        maybe_auto_renice(&state);
        let nice = state.lock().unwrap().registry.tasks["sh_renice"]
            .record
            .nice;
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(nice, crate::load::ELEVATED_NICE);
    }

    fn spawn_dummy_pgrp() -> std::process::Child {
        #[cfg(unix)]
        {
            let mut cmd = crate::sys::command_std("sleep");
            cmd.arg("30");
            crate::sys::apply_new_session_std(&mut cmd);
            cmd.spawn().expect("spawn dummy pgrp")
        }
        #[cfg(windows)]
        {
            use std::process::Stdio;
            crate::sys::command_std("cmd")
                .args(["/C", "ping", "-n", "30", "127.0.0.1"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn dummy process")
        }
    }

    fn install_test_session(state: &Shared, tx: OutTx, writer: tokio::task::AbortHandle) {
        let mut st = state.lock().unwrap();
        st.conns.insert(
            1,
            ConnHandle {
                kind: crate::proto::ClientKind::Extension,
                role: ConnRole::Parent,
                child_id: None,
                session_id: Some("sess".into()),
                tx,
                die: std::sync::Arc::new(Notify::new()),
                written: std::sync::Arc::new(Mutex::new(HashMap::new())),
                writer,
                supervisor: false,
            },
        );
        st.sessions.insert(
            "sess".into(),
            SessionEntry {
                pi_pid: 1,
                conn_id: Some(1),
                cwd: None,
                extension_version: None,
                protocol: Some(7),
                connected_at: 1,
                last_seen: 1,
                activity: 0,
                ended_clean: false,
            },
        );
    }

    /// A record keeps at most `MAX_RECORD_COMMAND_BYTES` of its command, so
    /// `list` and `TaskStarted` stay within a frame. Built through the queue,
    /// which spawns nothing: Linux caps one argv entry at 128 KiB.
    #[test]
    fn record_command_is_clipped_on_a_character_boundary() {
        let cap = crate::proto::MAX_RECORD_COMMAND_BYTES;
        let home = std::env::temp_dir().join(format!(
            "pi-famulus-clip-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let out_path = registry::task_output_path(&home, "sess", "sh_clip");
        std::fs::create_dir_all(out_path.parent().unwrap()).unwrap();
        let state = Arc::new(Mutex::new(DaemonState::new(
            home.clone(),
            Registry::new(home.clone()),
            false,
        )));
        // A 3-byte character starting one byte before the cut ("…" is 3 bytes).
        let kept = "a".repeat(cap - "…".len() - 1);
        let command = format!("{kept}中{}", "b".repeat(1024));
        enqueue_shell(
            &state,
            QueuedShell {
                task_id: "sh_clip".into(),
                session_id: "sess".into(),
                conn_id: 1,
                kind: TaskKind::Shell,
                command,
                cwd: "/tmp".into(),
                env: HashMap::new(),
                timeout_ms: None,
                origin: None,
                key: None,
                label: None,
                shell: None,
                script_lease: None,
                out_path,
                queued_at_ms: now_ms(),
            },
        )
        .unwrap();
        let stored = state.lock().unwrap().registry.tasks["sh_clip"]
            .record
            .command
            .clone();
        let _ = std::fs::remove_dir_all(&home);
        assert!(stored.len() <= cap, "{}", stored.len());
        assert_eq!(stored, format!("{kept}…"));
    }

    /// A daemon with sessions on disk and in memory, all disconnected, and
    /// the candidates a scan finds for them.
    fn gc_fixture(tag: &str, sids: &[&str]) -> (Shared, Vec<crate::gc::Candidate>, u64) {
        let home = std::env::temp_dir().join(format!(
            "pi-famulus-commit-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let mut st = DaemonState::new(home.clone(), Registry::new(home.clone()), false);
        for sid in sids {
            std::fs::create_dir_all(home.join("sessions").join(sid).join("tasks")).unwrap();
            st.sessions.insert((*sid).into(), gc_session(None, 1));
        }
        let since = st.activity_seq;
        let found = crate::gc::scan_tiered(&home, &HashSet::new(), 0, 0, &mut Default::default());
        assert_eq!(found.len(), sids.len());
        (Arc::new(Mutex::new(st)), found, since)
    }

    fn gc_session(conn_id: Option<u64>, last_seen: u64) -> SessionEntry {
        SessionEntry {
            pi_pid: 1,
            conn_id,
            cwd: None,
            extension_version: None,
            protocol: Some(7),
            connected_at: 1,
            last_seen,
            activity: 0,
            ended_clean: false,
        }
    }

    fn gc_task(st: &mut DaemonState, sid: &str, task_id: &str, status: TaskStatus) {
        let mut rec = sample_shell(&st.home, task_id, 0, false);
        rec.session_id = sid.into();
        rec.status = status;
        let output = Arc::new(Mutex::new(task::OutputState::new(None, 0)));
        st.registry
            .tasks
            .insert(task_id.into(), TaskEntry::bare(rec, output));
    }

    #[test]
    fn session_removal_spares_sessions_active_again_since_the_scan() {
        let (state, found, chosen_at) = gc_fixture("active", &["back", "bounced", "busy", "gone"]);
        let mut st = state.lock().unwrap();
        // Between scan and commit: a Hello, a Hello followed by a disconnect,
        // and a task still running.
        st.sessions.insert("back".into(), gc_session(Some(9), 1));
        let mut bounced = gc_session(None, 1);
        bounced.activity = chosen_at + 1;
        st.sessions.insert("bounced".into(), bounced);
        gc_task(&mut st, "busy", "sh_busy", TaskStatus::Running);
        gc_task(&mut st, "back", "sh_back", TaskStatus::Completed);
        gc_task(&mut st, "gone", "sh_gone", TaskStatus::Completed);

        let removed = commit_session_removals(&mut st, &found, chosen_at);

        assert_eq!(removed, ["gone"]);
        let sessions = st.home.join("sessions");
        for sid in ["back", "bounced", "busy"] {
            assert!(st.sessions.contains_key(sid), "{sid}");
            assert!(sessions.join(sid).is_dir(), "{sid}");
        }
        assert!(st.registry.tasks.contains_key("sh_busy"));
        assert!(st.registry.tasks.contains_key("sh_back"));
        assert!(!st.sessions.contains_key("gone"));
        assert!(!st.registry.tasks.contains_key("sh_gone"));
        assert!(!sessions.join("gone").exists());
        crate::gc::empty_trash(&st.home);
        assert_eq!(
            std::fs::read_dir(crate::gc::trash_dir(&st.home))
                .unwrap()
                .count(),
            0
        );
        let _ = std::fs::remove_dir_all(&st.home);
    }

    /// After an upgrade, restored sessions are disconnected until their
    /// clients reconnect.
    #[test]
    fn session_removal_waits_for_the_handover_grace() {
        let (state, found, chosen_at) = gc_fixture("hold", &["restored"]);
        let mut st = state.lock().unwrap();
        st.hold_idle = true;
        assert!(commit_session_removals(&mut st, &found, chosen_at).is_empty());
        assert!(st.sessions.contains_key("restored"));
        assert!(st.home.join("sessions/restored").is_dir());

        st.hold_idle = false;
        assert_eq!(
            commit_session_removals(&mut st, &found, chosen_at),
            ["restored"]
        );
        assert!(!st.sessions.contains_key("restored"));
        assert!(!st.home.join("sessions/restored").exists());
        let _ = std::fs::remove_dir_all(&st.home);
    }

    /// A parked child can be resumed as long as the daemon knows it, so its
    /// pi session file outlives even a zero `subagentSessionRetention`.
    #[tokio::test]
    async fn agent_gc_keeps_the_session_file_of_a_parked_child() {
        let home = std::env::temp_dir().join(format!(
            "pi-famulus-archive-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let archive = home.join("agents").join("sessions");
        std::fs::create_dir_all(&archive).unwrap();
        let parked = archive.join("parked.jsonl");
        let orphan = archive.join("orphan.jsonl");
        std::fs::write(&parked, "{}\n").unwrap();
        std::fs::write(&orphan, "{}\n").unwrap();
        set_age(&parked, 60_000);
        set_age(&orphan, 60_000);
        std::fs::write(
            home.join("agents/ch_parked.json"),
            serde_json::json!({
                "child_id": "ch_parked", "parent_session": "s1", "run_id": "r1",
                "name": "a", "token": "t", "argv": [], "cwd": "/tmp", "env": {},
                "residency": "parked", "activity": "idle", "driver": "parent",
                "session_file": parked, "pi_session_id": null,
                "cache_expires_at": null, "last_text": ""
            })
            .to_string(),
        )
        .unwrap();
        let state = Arc::new(Mutex::new(DaemonState::new(
            home.clone(),
            Registry::new(home.clone()),
            false,
        )));
        let day = 86_400_000;
        run_agent_gc(&state, day, Some(0)).await;
        assert!(parked.exists(), "resumable child lost its session");
        assert!(!orphan.exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A parked control record on disk, last written a minute ago.
    fn parked_record(home: &std::path::Path, id: &str, parent: &str, idle_since: u64) {
        let path = home.join(format!("agents/{id}.json"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let record = serde_json::json!({
            "child_id": id, "parent_session": parent, "run_id": "r1", "name": "n",
            "token": "t", "argv": ["pi"], "cwd": "/tmp", "env": {},
            "residency": "parked", "activity": "idle", "driver": "parent",
            "session_file": null, "pi_session_id": null, "cache_expires_at": null,
            "last_text": "", "idle_since": idle_since,
        });
        std::fs::write(&path, record.to_string()).unwrap();
        set_age(&path, 60_000);
    }

    fn set_age(path: &std::path::Path, age_ms: u64) {
        let at = std::time::SystemTime::now() - Duration::from_millis(age_ms);
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(at).unwrap();
    }

    fn gc_home(tag: &str) -> PathBuf {
        let home = std::env::temp_dir().join(format!(
            "pi-famulus-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&home).unwrap();
        home
    }

    fn daemon_over(home: &std::path::Path) -> Shared {
        Arc::new(Mutex::new(DaemonState::new(
            home.to_path_buf(),
            Registry::new(home.to_path_buf()),
            false,
        )))
    }

    /// Candidates the commit cannot carry out do not use up the limit: an
    /// idle exit would remove nothing for as long as they sort first.
    #[cfg(unix)]
    #[tokio::test]
    async fn sessions_that_cannot_be_removed_do_not_use_up_the_removal_limit() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: takes no arguments and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let home = gc_home("limit-spared");
        let dir = |sid: &str| home.join("sessions").join(sid);
        for sid in ["a-held", "b-held", "c-held", "d-gone", "e-gone", "f-over"] {
            std::fs::create_dir_all(dir(sid).join("tasks")).unwrap();
            std::fs::write(dir(sid).join("tasks/sh_1.json"), "{}").unwrap();
        }
        // A directory that may not be written to cannot be moved.
        let mode = |sid: &str, mode| {
            std::fs::set_permissions(dir(sid), std::fs::Permissions::from_mode(mode)).unwrap();
        };
        for sid in ["a-held", "b-held", "c-held"] {
            mode(sid, 0o500);
        }

        run_session_gc(&daemon_over(&home), 0, 0, 2).await;

        for sid in ["a-held", "b-held", "c-held", "f-over"] {
            assert!(dir(sid).is_dir(), "{sid}");
        }
        assert!(!dir("d-gone").exists());
        assert!(!dir("e-gone").exists());
        for sid in ["a-held", "b-held", "c-held"] {
            mode(sid, 0o700);
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A session evicted from memory takes "seen since the scan" with it.
    #[tokio::test]
    async fn session_removal_spares_a_visit_that_memory_has_since_forgotten() {
        let (state, found, since) = gc_fixture("evicted", &["sess"]);
        let writer = tokio::spawn(std::future::pending::<()>()).abort_handle();
        let (tx, _rx) = mpsc::channel(8);
        install_test_session(&state, tx, writer);
        let mut st = state.lock().unwrap();
        let task = st.home.join("sessions/sess/tasks/sh_new.json");
        std::fs::write(&task, "{}").unwrap();
        for n in 0..DISCONNECTED_SESSIONS_MEM_MAX {
            st.sessions
                .insert(format!("other-{n}"), gc_session(None, u64::MAX));
        }

        remove_conn(&mut st, 1, "closed");
        assert!(!st.sessions.contains_key("sess"), "not evicted");

        assert_eq!(commit_session_removals(&mut st, &found, since), [""; 0]);
        assert!(task.is_file());
        // A scan that begins afterwards has nothing to miss.
        let since = st.activity_seq;
        assert_eq!(commit_session_removals(&mut st, &found, since), ["sess"]);
        let _ = std::fs::remove_dir_all(&st.home);
    }

    /// A gone session, and a daemon that runs `hook` around its rename.
    fn hooked_removal(tag: &str, hook: GcCommitHook) -> (PathBuf, Shared) {
        let home = gc_home(tag);
        std::fs::create_dir_all(home.join("sessions/s/tasks")).unwrap();
        std::fs::write(home.join("sessions/s/tasks/sh_1.json"), "old").unwrap();
        let state = daemon_over(&home);
        state.lock().unwrap().gc_commit_hook = Some(hook);
        (home, state)
    }

    fn entries(dir: &std::path::Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .map(|d| d.map(|e| e.unwrap().path()).collect())
            .unwrap_or_default()
    }

    fn own_marker(session: &std::path::Path) {
        let owner = serde_json::json!({"pid": std::process::id()});
        std::fs::write(session.join("owner.json"), owner.to_string()).unwrap();
    }

    /// A `pi --resume` may write between the commit's last look and its
    /// rename.
    #[tokio::test]
    async fn a_session_written_to_as_it_is_removed_is_put_back() {
        let owner: fn(&std::path::Path) = own_marker;
        let wake: fn(&std::path::Path) = |session| {
            std::fs::create_dir_all(session.join("agents")).unwrap();
            write_agent_record(session, true);
        };
        for (tag, write, written) in [
            ("late-owner", owner, "owner.json"),
            ("late-wake", wake, "agents/ch_0000000a.json"),
        ] {
            let (home, state) = hooked_removal(
                tag,
                Arc::new(move |renamed, path| {
                    if !renamed {
                        write(path);
                    }
                }),
            );

            run_session_gc(&state, 0, 0, usize::MAX).await;

            let session = home.join("sessions/s");
            assert!(session.join(written).is_file(), "{tag}");
            assert!(session.join("tasks/sh_1.json").is_file(), "{tag}");
            assert_eq!(entries(&crate::gc::trash_dir(&home)), Vec::<PathBuf>::new());
            let _ = std::fs::remove_dir_all(&home);
        }
    }

    /// The writer may have made the directory anew by then: neither is
    /// overwritten or deleted.
    #[tokio::test]
    async fn a_removed_session_that_cannot_be_put_back_is_left_in_the_trash() {
        let (home, state) = hooked_removal(
            "late-recreated",
            Arc::new(|renamed, path| {
                if !renamed {
                    own_marker(path);
                } else {
                    std::fs::create_dir_all(path.join("tasks")).unwrap();
                    std::fs::write(path.join("tasks/sh_1.json"), "new").unwrap();
                }
            }),
        );

        run_session_gc(&state, 0, 0, usize::MAX).await;
        // Nor by a later sweep.
        state.lock().unwrap().gc_commit_hook = None;
        run_session_gc(&state, 86_400_000, 86_400_000, usize::MAX).await;
        crate::gc::empty_trash(&home);

        let read = |path: PathBuf| std::fs::read_to_string(path).unwrap();
        assert_eq!(read(home.join("sessions/s/tasks/sh_1.json")), "new");
        let kept = entries(&crate::gc::trash_dir(&home));
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(read(kept[0].join("tasks/sh_1.json")), "old");
        assert!(kept[0].join("owner.json").is_file());
        let log = read(home.join("manager.log"));
        let lines = log.lines().filter(|l| l.contains("left in the trash"));
        assert_eq!(lines.count(), 1, "{log}");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// As `run_session_gc` commits: with the trash it has made.
    fn commit_session_removals(
        st: &mut DaemonState,
        batch: &[crate::gc::Candidate],
        since: u64,
    ) -> Vec<String> {
        std::fs::create_dir_all(crate::gc::trash_dir(&st.home)).unwrap();
        let mut stranded = Vec::new();
        let removed = super::commit_session_removals(st, batch, since, &mut stranded);
        assert_eq!(stranded, Vec::<PathBuf>::new());
        removed
    }

    /// Yield until `ready`, for what another task is about to do.
    async fn until(what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !ready() {
            assert!(std::time::Instant::now() < deadline, "timed out: {what}");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// An idle daemon on a manual clock whose idle timer has fired and whose
    /// sweep on the way out is held until the returned guard is dropped.
    async fn idle_sweep_held(
        home: &std::path::Path,
    ) -> (
        Shared,
        tokio::sync::OwnedMutexGuard<Option<crate::hosted::session_migration::Migration>>,
    ) {
        let state = daemon_over(home);
        let sweeper = Arc::new(SessionSweeper {
            retention_ms: 86_400_000,
            empty_retention_ms: 86_400_000,
            archive_retention_ms: 86_400_000,
            sweep_from_ms: 0,
            migration: Default::default(),
            swept: Default::default(),
            idle_sweep: Default::default(),
        });
        let held = sweeper.migration.clone().lock_owned().await;
        {
            let mut st = state.lock().unwrap();
            st.clock = crate::clock::Clock::manual_for_test();
            st.sweeper = Some(sweeper.clone());
        }
        maybe_arm_idle_timer(&state);
        step_idle(&state).await;
        until("the session sweep", || {
            sweeper.swept.load(std::sync::atomic::Ordering::Acquire)
        })
        .await;
        (state, held)
    }

    /// Run the armed idle timer's grace out.
    async fn step_idle(state: &Shared) {
        let clock = state.lock().unwrap().clock.clone();
        let manual = clock.manual().unwrap();
        until("an idle timer", || {
            manual.status().pending.iter().any(|t| t.label == "idle")
        })
        .await;
        manual.advance(IDLE_SHUTDOWN.as_millis() as u64);
    }

    async fn idle_timer_done(state: &Shared) {
        until("the idle timer's decision", || {
            let st = state.lock().unwrap();
            st.idle_timer.as_ref().is_none_or(|t| t.is_finished())
        })
        .await;
    }

    /// A daemon over `files` archived session files an hour old, about to
    /// sweep on its way out, keeping them for a second.
    fn idle_archive(tag: &str, files: usize) -> (PathBuf, Shared) {
        let home = gc_home(tag);
        for n in 0..files {
            archived_session(&home, &format!("2026_ch_{n:08x}.jsonl"));
        }
        let state = daemon_over(&home);
        sweeper_over(&state);
        (home, state)
    }

    /// Session files older than a second are expired.
    fn sweeper_over(state: &Shared) {
        state.lock().unwrap().sweeper = Some(Arc::new(SessionSweeper {
            retention_ms: 86_400_000,
            empty_retention_ms: 86_400_000,
            archive_retention_ms: 1_000,
            sweep_from_ms: 0,
            migration: Default::default(),
            swept: Default::default(),
            idle_sweep: Default::default(),
        }));
    }

    fn archive_count(home: &std::path::Path) -> usize {
        std::fs::read_dir(home.join("agents/sessions"))
            .unwrap()
            .count()
    }

    /// The pis that have these files open have not said so yet.
    #[tokio::test]
    async fn an_idle_exit_in_the_upgrade_grace_keeps_every_session_file() {
        let (home, state) = idle_archive("idle-grace", 1);
        state.lock().unwrap().hold_idle = true;

        sweep_before_idle_exit(state.clone()).await;

        assert_eq!(archive_count(&home), 1);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn an_idle_exit_removes_a_bounded_number_of_session_files() {
        let (home, state) = idle_archive("idle-bound", IDLE_SWEEP_MAX_ARCHIVES + 1);

        sweep_before_idle_exit(state.clone()).await;

        assert_eq!(archive_count(&home), 1);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Files that are kept are examined like any other: the sweep on the way
    /// out looks at so many, whatever it removes.
    #[tokio::test]
    async fn an_idle_exit_examines_a_bounded_number_of_session_files() {
        let home = gc_home("idle-examined");
        let cap = crate::gc::MAX_PARKED_AGENTS_PER_SESSION;
        // As many kept, each for a record naming it, as one exit examines.
        for n in 0..IDLE_SWEEP_MAX_ARCHIVES {
            let kept = archived_session(&home, &format!("a{n:04}.jsonl"));
            let id = format!("ch_{n:08x}");
            parked_record(&home, &id, &format!("s{}", n / cap), now_ms() - 3_600_000);
            let record = home.join(format!("agents/{id}.json"));
            let mut v: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
            v["session_file"] = serde_json::json!(kept);
            std::fs::write(&record, v.to_string()).unwrap();
        }
        let beyond = archived_session(&home, "b.jsonl");
        let state = daemon_over(&home);
        sweeper_over(&state);

        sweep_before_idle_exit(state.clone()).await;

        assert!(beyond.exists(), "examined past the bound");
        assert_eq!(archive_count(&home), IDLE_SWEEP_MAX_ARCHIVES + 1);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Claimed files stay for good: they must not fill the bound at every
    /// exit and leave the rest unexamined.
    #[tokio::test]
    async fn claimed_files_do_not_use_up_an_idle_exits_bound() {
        let home = gc_home("idle-claimed-files");
        let claimed: Vec<PathBuf> = (0..IDLE_SWEEP_MAX_ARCHIVES)
            .map(|n| {
                let file = archived_session(&home, &format!("a{n:04}.jsonl"));
                std::fs::canonicalize(file).unwrap()
            })
            .collect();
        std::fs::write(
            home.join("claimed-sessions.json"),
            serde_json::to_vec(&claimed).unwrap(),
        )
        .unwrap();
        let other = archived_session(&home, "b.jsonl");
        let state = daemon_over(&home);
        sweeper_over(&state);

        sweep_before_idle_exit(state.clone()).await;

        assert!(!other.exists());
        assert_eq!(archive_count(&home), IDLE_SWEEP_MAX_ARCHIVES);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// `manager.log` is a pipe nobody reads, so writing to it does not
    /// return: the state lock must be free meanwhile.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn the_idle_sweep_writes_its_log_without_the_state_lock() {
        let (home, state) = idle_archive("idle-log", 1);
        let log = home.join("manager.log");
        let _ = std::fs::remove_file(&log);
        let path = std::ffi::CString::new(log.to_str().unwrap()).unwrap();
        // SAFETY: a NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);

        let sweep = tokio::spawn(sweep_before_idle_exit(state.clone()));
        until("the archive sweep", || archive_count(&home) == 0).await;
        // Long enough for the sweep to be at its log line.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let free = state.try_lock().is_ok();
        let blocked = !sweep.is_finished();
        let reader = std::fs::File::options()
            .read(true)
            .write(true)
            .open(&log)
            .unwrap();
        sweep.await.unwrap();
        drop(reader);

        assert!(blocked, "the log line did not wait for a reader");
        assert!(free, "the state lock is held across a log write");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// After a crash the live pis reconnect within moments, and until then
    /// nothing says what they have open.
    #[tokio::test]
    async fn an_idle_exit_waits_for_the_reconnect_grace_to_sweep_the_archive() {
        let home = gc_home("idle-early");
        std::fs::write(
            home.join("config.json"),
            r#"{"subagentSessionRetention":"1s"}"#,
        )
        .unwrap();
        let file = archived_session(&home, "2026_ch_0000000a.jsonl");
        let state = manual_daemon(&home);
        spawn_session_gc(&state);
        maybe_arm_idle_timer(&state);

        // The idle grace runs out, short of the reconnect grace.
        step_idle(&state).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(file.exists(), "swept before the reconnect grace");
        assert!(!state.lock().unwrap().shutdown);

        idle_exit(&state).await;
        assert!(!file.exists(), "left in the archive");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A sweeper whose reconnect grace ends at 60 s on the daemon clock.
    fn sweeper_in_grace(state: &Shared, sweep: impl FnOnce(&mut SessionSweeper)) {
        sweeper_over(state);
        let mut st = state.lock().unwrap();
        let sweeper = Arc::get_mut(st.sweeper.as_mut().unwrap()).unwrap();
        sweeper.sweep_from_ms = 60_000;
        sweep(sweeper);
    }

    async fn idle_exit(state: &Shared) {
        let clock = state.lock().unwrap().clock.clone();
        until("the idle exit", || {
            clock
                .manual()
                .unwrap()
                .advance(IDLE_SHUTDOWN.as_millis() as u64);
            state.lock().unwrap().shutdown
        })
        .await;
    }

    /// Run the idle grace out, and give what it starts the time to be done.
    async fn idle_period_in_grace(state: &Shared) {
        maybe_arm_idle_timer(state);
        step_idle(state).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    #[tokio::test]
    async fn an_idle_exit_waits_for_the_reconnect_grace_to_sweep_sessions() {
        let home = gc_home("idle-early-session");
        let session = home.join("sessions/s");
        std::fs::create_dir_all(&session).unwrap();
        let state = manual_daemon(&home);
        sweeper_in_grace(&state, |sweeper| sweeper.empty_retention_ms = 0);

        idle_period_in_grace(&state).await;
        assert!(session.is_dir(), "swept before the reconnect grace");
        assert!(!state.lock().unwrap().shutdown);

        idle_exit(&state).await;
        assert!(!session.exists(), "left behind");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn an_idle_exit_waits_for_the_reconnect_grace_to_migrate() {
        let legacy = LegacyHome::new("idle-early-migration");
        let file = legacy.child("ch_0000000a", false, 2);
        let state = manual_daemon(&legacy.home);
        let migration = crate::hosted::session_migration::Migration::discover(&legacy.home);
        sweeper_in_grace(&state, |sweeper| {
            sweeper.archive_retention_ms = 60 * 86_400_000;
            sweeper.migration = Arc::new(tokio::sync::Mutex::new(Some(migration)));
        });

        idle_period_in_grace(&state).await;
        legacy.assert_kept(&file, "ch_0000000a");
        assert!(!state.lock().unwrap().shutdown);

        idle_exit(&state).await;
        assert!(legacy.archived(&file).is_file(), "never migrated");
    }

    /// The second idle period finds the first one's sweep still waiting.
    #[tokio::test]
    async fn a_second_idle_period_does_not_exit_past_a_waiting_sweep() {
        let home = gc_home("idle-twice");
        let file = archived_session(&home, "2026_ch_0000000a.jsonl");
        let state = manual_daemon(&home);
        sweeper_in_grace(&state, |_| {});

        idle_period_in_grace(&state).await;
        // A connection comes, which aborts the timer, and goes.
        state.lock().unwrap().idle_timer.take().unwrap().abort();
        idle_period_in_grace(&state).await;
        assert!(!state.lock().unwrap().shutdown, "exited past the sweep");
        assert!(file.exists());

        idle_exit(&state).await;
        assert!(!file.exists(), "left in the archive");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn an_upgrade_during_the_idle_sweep_is_not_shut_down() {
        let home = gc_home("idle-upgrade");
        let (state, held) = idle_sweep_held(&home).await;
        state.lock().unwrap().upgrading = true;
        drop(held);
        idle_timer_done(&state).await;
        assert!(!state.lock().unwrap().shutdown);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The quiesce of a real upgrade, and its undoing when the exec fails.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_upgrade_quiesce_stops_the_idle_timer_and_its_resume_rearms_it() {
        let home = gc_home("idle-quiesce");
        let (state, held) = idle_sweep_held(&home).await;
        crate::handover::park_requests(&state);
        assert!(state.lock().unwrap().idle_timer.is_none());
        drop(held);
        // The next idle period, after the upgrade did not happen.
        crate::handover::resume(&state);
        assert!(!state.lock().unwrap().shutdown);
        step_idle(&state).await;
        until("the idle exit", || state.lock().unwrap().shutdown).await;
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A ready upgrade that will not be able to exec.
    #[cfg(unix)]
    fn ready_upgrade(state: &Shared) {
        let mut st = state.lock().unwrap();
        st.upgrade_pending = true;
        st.upgrade_ready = Some(crate::handover::Ready {
            exe: st.home.join("no-such-binary"),
            to_version: "next".into(),
            trigger: "test".into(),
        });
    }

    /// The serve loop has the ready upgrade and is stopping the bridge; the
    /// quiesce has not started.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_idle_sweep_ending_before_the_quiesce_leaves_the_upgrade_alone() {
        let home = gc_home("idle-claimed");
        let (state, held) = idle_sweep_held(&home).await;
        ready_upgrade(&state);
        assert!(crate::handover::claim(&state).is_some());
        drop(held);
        idle_timer_done(&state).await;
        assert!(!state.lock().unwrap().shutdown);
        // Nor does an idle period that starts now.
        maybe_arm_idle_timer(&state);
        assert!(state.lock().unwrap().idle_timer.is_none());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_shutdown_decided_before_perform_is_not_followed_by_an_exec() {
        let home = gc_home("shutdown-first");
        let state = manual_daemon(&home);
        ready_upgrade(&state);
        let ready = crate::handover::claim(&state).unwrap();
        state.lock().unwrap().shutdown = true;
        let file = std::fs::File::create(home.join("fd")).unwrap();
        let fd = std::os::fd::AsRawFd::as_raw_fd(&file);

        let error = crate::handover::perform(&state, fd, fd, ready).await;

        assert!(!error.starts_with("exec "), "{error}");
        idle_exit_arms_again(&state).await;
        let _ = std::fs::remove_dir_all(&home);
    }

    fn manual_daemon(home: &std::path::Path) -> Shared {
        let state = daemon_over(home);
        state.lock().unwrap().clock = crate::clock::Clock::manual_for_test();
        state
    }

    /// Run out the reconnect grace, if one is under way.
    async fn grace_over(state: &Shared) {
        let clock = state.lock().unwrap().clock.clone();
        until("the end of the grace", || {
            let held = state.lock().unwrap().hold_idle;
            if held {
                clock
                    .manual()
                    .unwrap()
                    .advance(HANDOVER_GRACE.as_millis() as u64);
            }
            !held
        })
        .await;
    }

    /// Nothing of an upgrade that is over keeps the daemon from idling out.
    /// The shutdown that ended it, if any, is withdrawn to see that.
    async fn idle_exit_arms_again(state: &Shared) {
        {
            let mut st = state.lock().unwrap();
            assert!(!st.upgrade_pending && !st.upgrading);
            st.shutdown = false;
        }
        grace_over(state).await;
        maybe_arm_idle_timer(state);
        step_idle(state).await;
        until("the idle exit", || state.lock().unwrap().shutdown).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_upgrade_that_passes_preflight_after_a_shutdown_is_never_ready() {
        let home = gc_home("preflight-late");
        let state = manual_daemon(&home);
        {
            let mut st = state.lock().unwrap();
            st.upgrade_pending = true;
            st.shutdown = true;
        }
        let exe = home.join("no-such-binary");

        crate::handover::preflight_done(&state, "test".into(), Ok((exe, "next".into())));

        assert!(state.lock().unwrap().upgrade_ready.is_none());
        assert!(!crate::handover::request(&state, "test"));
        idle_exit_arms_again(&state).await;
        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_preflight_leaves_the_idle_exit_to_arm_again() {
        let home = gc_home("preflight-failed");
        let state = manual_daemon(&home);
        state.lock().unwrap().upgrade_pending = true;

        crate::handover::preflight_done(&state, "test".into(), Err("unfit".into()));

        idle_exit_arms_again(&state).await;
        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_daemon_shutting_down_does_not_claim_a_ready_upgrade() {
        let home = gc_home("claim-late");
        let state = manual_daemon(&home);
        ready_upgrade(&state);
        state.lock().unwrap().shutdown = true;

        assert!(crate::handover::claim(&state).is_none());

        idle_exit_arms_again(&state).await;
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Decided while the quiesce waits for a request in flight.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_shutdown_decided_during_the_quiesce_stops_the_exec() {
        let home = gc_home("shutdown-quiesce");
        let state = manual_daemon(&home);
        ready_upgrade(&state);
        let ready = crate::handover::claim(&state).unwrap();
        let inflight = state.lock().unwrap().inflight.clone();
        inflight.store(1, std::sync::atomic::Ordering::SeqCst);
        let file = std::fs::File::create(home.join("fd")).unwrap();
        let fd = std::os::fd::AsRawFd::as_raw_fd(&file);
        let performing = crate::handover::perform(&state, fd, fd, ready);
        let decide = async {
            until("the quiesce", || state.lock().unwrap().upgrading).await;
            state.lock().unwrap().shutdown = true;
            inflight.store(0, std::sync::atomic::Ordering::SeqCst);
        };

        let (error, ()) = tokio::join!(performing, decide);

        assert!(!error.starts_with("exec "), "{error}");
        idle_exit_arms_again(&state).await;
        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_signal_during_an_upgrade_stops_the_exec() {
        let home = gc_home("shutdown-signal");
        let state = manual_daemon(&home);
        ready_upgrade(&state);
        let ready = crate::handover::claim(&state).unwrap();
        let file = std::fs::File::create(home.join("fd")).unwrap();
        let fd = std::os::fd::AsRawFd::as_raw_fd(&file);
        let performing = crate::handover::perform(&state, fd, fd, ready);

        let error =
            crate::handover::unless_signalled(&state, std::future::ready(()), performing).await;

        assert!(!error.starts_with("exec "), "{error}");
        assert!(state.lock().unwrap().shutdown);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The part of a quiesce that stops the daemon being told what pis have
    /// open: requests parked, every connection closed.
    #[cfg(unix)]
    fn quiesce(state: &Shared) {
        crate::handover::park_requests(state);
        let _ = close_all_connections(state, "upgrade");
    }

    /// A session whose pi is gone, removable by any session sweep.
    #[cfg(unix)]
    fn removable_session(home: &std::path::Path) -> PathBuf {
        gone_session(home, "gone", dead_pid());
        home.join("sessions/gone")
    }

    #[cfg(unix)]
    fn scanned_sessions(home: &std::path::Path) -> Vec<crate::gc::Candidate> {
        crate::gc::scan_tiered(home, &HashSet::new(), 0, 0, &mut Default::default())
    }

    /// A finished task of long ago, in memory and on disk.
    #[cfg(unix)]
    fn finished_task(state: &Shared, home: &std::path::Path) -> PathBuf {
        let mut record = sample_shell(home, "t_old", 0, false);
        record.status = TaskStatus::Completed;
        record.ended_at = Some(1);
        let output = PathBuf::from(&record.output_path);
        std::fs::create_dir_all(output.parent().unwrap()).unwrap();
        std::fs::write(&output, "kept").unwrap();
        registry::persist_record(home, &record).unwrap();
        state.lock().unwrap().registry.tasks.insert(
            "t_old".into(),
            TaskEntry::bare(
                record,
                Arc::new(Mutex::new(task::OutputState::new(None, 0))),
            ),
        );
        output
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_quiesced_daemon_removes_no_session() {
        let home = gc_home("quiet-session");
        let dir = removable_session(&home);
        let state = daemon_over(&home);
        quiesce(&state);

        run_session_gc(&state, 0, 0, usize::MAX).await;

        assert!(dir.is_dir());
        crate::handover::resume(&state);
        run_session_gc(&state, 0, 0, usize::MAX).await;
        assert!(!dir.exists(), "not swept once the quiesce is over");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_session_scan_from_before_the_quiesce_commits_nothing() {
        let home = gc_home("quiet-session-commit");
        let dir = removable_session(&home);
        let state = daemon_over(&home);
        let found = scanned_sessions(&home);
        assert_eq!(found.len(), 1);
        quiesce(&state);

        let removed = commit_session_removals(&mut state.lock().unwrap(), &found, 0);

        assert!(removed.is_empty());
        assert!(dir.is_dir());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_quiesced_daemon_removes_no_record_and_no_archive() {
        let home = gc_home("quiet-agents");
        parked_record(&home, "ch_0000000a", "s1", now_ms() - 3_600_000);
        let archived = archived_session(&home, "2026_ch_0000000b.jsonl");
        let state = daemon_over(&home);
        quiesce(&state);

        run_agent_gc(&state, 1, Some(1)).await;

        assert_eq!(record_ids(&home), ["ch_0000000a"]);
        assert!(archived.exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_record_or_archive_chosen_before_the_quiesce_is_left() {
        let home = gc_home("quiet-commit");
        parked_record(&home, "ch_0000000a", "s1", now_ms() - 3_600_000);
        let archived = archived_session(&home, "2026_ch_0000000b.jsonl");
        let state = daemon_over(&home);
        let hosted = state.lock().unwrap().hosted.clone();
        let records =
            crate::gc::scan_agent_records_at(&home, &HashSet::new(), 1, 64, 256, now_ms(), true);
        assert_eq!(records.len(), 1);
        let cold = crate::gc::scan_subagent_sessions(&home, 1);
        assert_eq!(cold.len(), 1);
        quiesce(&state);

        assert!(hosted.commit_record_removals(&records).is_empty());
        assert!(hosted.evict_parked_for_gc(1, 256, 64, now_ms()).is_empty());
        assert_eq!(hosted.commit_archive_removals(&cold, 1, usize::MAX), Ok(0));

        assert_eq!(record_ids(&home), ["ch_0000000a"]);
        assert!(archived.exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The trim that a park runs, for a child that parks or exits meanwhile.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_park_during_a_quiesce_evicts_nobody() {
        let home = gc_home("quiet-trim");
        let cap = crate::gc::MAX_PARKED_AGENTS_PER_SESSION;
        for n in 0..cap {
            let at = now_ms() - 3_600_000 + n as u64;
            parked_record(&home, &format!("ch_{n:08x}"), "s1", at);
        }
        let state = daemon_over(&home);
        let hosted = state.lock().unwrap().hosted.clone();
        hosted.insert_warm_for_test("ch_ffffffff", "s1");
        quiesce(&state);

        hosted.park("ch_ffffffff", "test").unwrap();

        assert_eq!(record_ids(&home).len(), cap + 1);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_quiesced_daemon_moves_no_legacy_session_file() {
        let legacy = LegacyHome::new("quiet-migration");
        let file = legacy.child("ch_0000000a", false, 2);
        let (state, mut migration) = start_legacy(&legacy.home).await;
        let hosted = state.lock().unwrap().hosted.clone();
        quiesce(&state);

        run_session_migration(&state, &mut migration, usize::MAX).await;
        legacy.assert_kept(&file, "ch_0000000a");
        // A pass already under way.
        let pass = migration.as_mut().unwrap().pass(&hosted, now_ms(), 10);
        assert!(pass.moved.is_empty(), "{pass:?}");
        legacy.assert_kept(&file, "ch_0000000a");

        crate::handover::resume(&state);
        run_session_migration(&state, &mut migration, usize::MAX).await;
        assert!(legacy.archived(&file).exists(), "not moved once resumed");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_quiesced_daemon_removes_no_finished_task() {
        let home = gc_home("quiet-task");
        let state = daemon_over(&home);
        let output = finished_task(&state, &home);
        quiesce(&state);

        run_task_gc(&state, 1).await;

        assert!(output.exists());
        crate::handover::resume(&state);
        run_task_gc(&state, 1).await;
        assert!(!output.exists(), "not swept once resumed");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The quiesce closes the connections, and with them what says a claimed
    /// file that is not written yet is still open.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_quiesce_drops_no_claim_of_a_file_not_yet_written() {
        let home = gc_home("quiet-claim");
        let archive = home.join("agents/sessions");
        std::fs::create_dir_all(&archive).unwrap();
        let file = std::fs::canonicalize(&archive)
            .unwrap()
            .join("2026_ch_0000000f.jsonl");
        let state = daemon_over(&home);
        let hosted = state.lock().unwrap().hosted.clone();
        let writer = tokio::spawn(std::future::pending::<()>()).abort_handle();
        let (tx, _rx) = mpsc::channel(8);
        install_test_session(&state, tx, writer);
        hosted.open_session(1, file.to_str().unwrap(), false, None);
        assert!(hosted.claimed_files().unwrap().contains(&file));
        hosted.prune_claims();
        quiesce(&state);

        assert!(hosted.claimed_files().unwrap().contains(&file));
        let _ = std::fs::remove_dir_all(&home);
    }

    /// An upgraded image's grace: nothing has reconnected yet.
    #[tokio::test]
    async fn the_record_sweep_waits_out_the_upgrade_grace() {
        let home = gc_home("grace-records");
        parked_record(&home, "ch_0000000a", "s1", now_ms() - 3_600_000);
        let state = daemon_over(&home);
        state.lock().unwrap().hold_idle = true;

        run_agent_gc(&state, 1, None).await;

        assert_eq!(record_ids(&home), ["ch_0000000a"]);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn no_sweep_starts_once_a_shutdown_is_decided() {
        let home = gc_home("quiet-shutdown");
        let dir = removable_session(&home);
        parked_record(&home, "ch_0000000a", "s1", now_ms() - 3_600_000);
        let archived = archived_session(&home, "2026_ch_0000000b.jsonl");
        let state = daemon_over(&home);
        let output = finished_task(&state, &home);
        state.lock().unwrap().shutdown = true;

        run_session_gc(&state, 0, 0, usize::MAX).await;
        run_task_gc(&state, 1).await;
        run_agent_gc(&state, 1, Some(1)).await;

        assert!(dir.is_dir() && output.exists() && archived.exists());
        assert_eq!(record_ids(&home), ["ch_0000000a"]);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The connections an upgrade closed stay closed when it then fails: their
    /// pis need the same time to come back as after an upgrade.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_upgrade_that_fails_after_closing_connections_holds_the_sweeps() {
        let home = gc_home("quiet-failed");
        let dir = removable_session(&home);
        // The handover file cannot be written.
        std::fs::create_dir_all(crate::handover::file_path(&home)).unwrap();
        let state = manual_daemon(&home);
        ready_upgrade(&state);
        let ready = crate::handover::claim(&state).unwrap();
        let file = std::fs::File::create(home.join("fd")).unwrap();
        let fd = std::os::fd::AsRawFd::as_raw_fd(&file);

        let error = crate::handover::perform(&state, fd, fd, ready).await;

        assert!(error.starts_with("write "), "{error}");
        run_session_gc(&state, 0, 0, usize::MAX).await;
        assert!(dir.is_dir(), "swept before anyone could reconnect");
        grace_over(&state).await;
        run_session_gc(&state, 0, 0, usize::MAX).await;
        assert!(!dir.exists(), "never swept again");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// An idle daemon on a manual clock set to the wall clock, on which the
    /// children's idle clocks run, with its agent tick going.
    fn ticking_daemon(home: &std::path::Path) -> Shared {
        let state = manual_daemon(home);
        let clock = state.lock().unwrap().clock.clone();
        clock.manual().unwrap().set_now_ms(now_ms());
        start_agent_loops(&state);
        state
    }

    /// Step the clock until the daemon shuts itself down.
    async fn idles_out(state: &Shared) {
        let clock = state.lock().unwrap().clock.clone();
        until("the idle exit", || {
            clock.manual().unwrap().advance(600_000);
            state.lock().unwrap().shutdown
        })
        .await;
    }

    #[tokio::test]
    async fn a_child_a_user_only_looked_at_or_failed_to_prompt_is_parked() {
        for (op, success) in [
            ("get_entries", true),
            ("get_state", true),
            ("get_session_stats", false),
            ("prompt", false),
        ] {
            let home = gc_home("idle-look");
            let state = ticking_daemon(&home);
            let hosted = state.lock().unwrap().hosted.clone();
            let mut sent = hosted.insert_idle_for_test("ch_0000000a", "s1");
            let _ = hosted
                .answered_for_test(&mut sent, "ch_0000000a", op, "user", success)
                .await;

            idles_out(&state).await;

            assert_eq!(hosted.warm_count(), 0, "{op}");
            let _ = std::fs::remove_dir_all(&home);
        }
    }

    #[tokio::test]
    async fn a_parked_child_still_in_its_turn_blocks_the_idle_exit() {
        let home = gc_home("idle-winding");
        let state = manual_daemon(&home);
        let hosted = state.lock().unwrap().hosted.clone();
        let _sent = hosted.insert_idle_for_test("ch_0000000a", "s1");
        hosted.event_for_test("ch_0000000a", "agent_start");
        hosted.park("ch_0000000a", "test").unwrap();

        maybe_arm_idle_timer(&state);
        assert!(state.lock().unwrap().idle_timer.is_none());

        hosted.event_for_test("ch_0000000a", "agent_settled");
        maybe_arm_idle_timer(&state);
        step_idle(&state).await;
        until("the idle exit", || state.lock().unwrap().shutdown).await;
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A child that became warm with no connection to show for it, then parked.
    #[tokio::test]
    async fn activity_during_the_idle_sweep_leaves_a_later_idle_period_to_exit() {
        let home = gc_home("idle-again");
        let (state, held) = idle_sweep_held(&home).await;
        start_agent_loops(&state);
        state.lock().unwrap().hosted.set_warm("ch_0000000a", true);
        drop(held);
        idle_timer_done(&state).await;
        assert!(!state.lock().unwrap().shutdown);

        state.lock().unwrap().hosted.set_warm("ch_0000000a", false);
        let clock = state.lock().unwrap().clock.clone();
        until("the idle exit", || {
            clock.manual().unwrap().advance(250);
            state.lock().unwrap().shutdown
        })
        .await;
        let _ = std::fs::remove_dir_all(&home);
    }

    fn record_ids(home: &std::path::Path) -> Vec<String> {
        let mut ids: Vec<String> = std::fs::read_dir(home.join("agents"))
            .unwrap()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().unwrap();
                name.strip_suffix(".json").map(str::to_string)
            })
            .collect();
        ids.sort();
        ids
    }

    /// Start a daemon over `records` (id, parent, idle order) and run one
    /// agent GC tick. Returns the ids left on disk, which must be what is
    /// in memory too.
    async fn ids_after_a_tick(tag: &str, records: &[(String, String, u64)]) -> Vec<String> {
        let home = gc_home(tag);
        let base = now_ms() - 3_600_000;
        for (id, parent, order) in records {
            parked_record(&home, id, parent, base + order);
        }
        let state = daemon_over(&home);
        let day = 86_400_000;
        run_agent_gc(&state, day, Some(60 * day)).await;
        let left = record_ids(&home);
        let mut loaded: Vec<String> = state.lock().unwrap().hosted.all_ids().into_iter().collect();
        loaded.sort();
        assert_eq!(loaded, left, "memory and disk must hold the same records");
        let _ = std::fs::remove_dir_all(&home);
        left
    }

    #[tokio::test]
    async fn a_restart_holds_one_parent_to_its_cap_on_disk() {
        let records: Vec<_> = (0..512u64)
            .map(|i| (format!("ch_{i:04}"), "p".to_string(), i))
            .collect();
        let newest: Vec<String> = (448..512).map(|i| format!("ch_{i:04}")).collect();
        assert_eq!(ids_after_a_tick("cap-one", &records).await, newest);
    }

    /// Eight parents at 64 each are within the per-parent cap; the global cap
    /// keeps the newest 256, which is each parent's newest 32.
    #[tokio::test]
    async fn a_restart_holds_eight_parents_to_the_global_cap() {
        let records: Vec<_> = (0..512u64)
            .map(|i| (format!("ch_{i:04}"), format!("p{}", i % 8), i))
            .collect();
        let newest: Vec<String> = (256..512).map(|i| format!("ch_{i:04}")).collect();
        assert_eq!(ids_after_a_tick("cap-eight", &records).await, newest);
    }

    #[tokio::test]
    async fn a_parent_over_its_cap_loses_its_own_records_below_the_global_cap() {
        let records: Vec<_> = (0..150u64)
            .map(|i| {
                let parent = if i < 50 { "quiet" } else { "busy" };
                (format!("ch_{i:04}"), parent.to_string(), i)
            })
            .collect();
        let kept: Vec<String> = (0..50)
            .chain(86..150)
            .map(|i| format!("ch_{i:04}"))
            .collect();
        assert_eq!(ids_after_a_tick("cap-mixed", &records).await, kept);
    }

    /// Legacy child sessions of parked records idle for 25 hours, in pi's
    /// default per-cwd directory, as an upgraded daemon finds them.
    struct LegacyHome {
        home: PathBuf,
    }

    impl LegacyHome {
        fn new(tag: &str) -> LegacyHome {
            let home = gc_home(tag);
            std::fs::create_dir_all(home.join("pi/sessions/--w-a--")).unwrap();
            std::fs::create_dir_all(home.join("agents")).unwrap();
            LegacyHome { home }
        }

        fn child(&self, id: &str, claimed: bool, file_age_days: u64) -> PathBuf {
            let file = self
                .home
                .join(format!("pi/sessions/--w-a--/2026-01-01_{id}.jsonl"));
            std::fs::write(&file, format!("conversation of {id}")).unwrap();
            set_age(&file, file_age_days * 86_400_000);
            parked_record(&self.home, id, "s1", now_ms() - 25 * 3_600_000);
            let record = self.home.join(format!("agents/{id}.json"));
            let mut v: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
            v["session_file"] = serde_json::json!(file);
            v["claimed"] = serde_json::json!(claimed);
            std::fs::write(&record, v.to_string()).unwrap();
            set_age(&record, 60_000);
            file
        }

        fn archived(&self, file: &std::path::Path) -> PathBuf {
            self.home
                .join("agents/sessions")
                .join(file.file_name().unwrap())
        }

        fn assert_kept(&self, file: &std::path::Path, id: &str) {
            assert_eq!(
                std::fs::read_to_string(file).ok(),
                Some(format!("conversation of {id}")),
                "{id}"
            );
            assert!(!self.archived(file).exists(), "{id}");
        }

        fn log(&self) -> String {
            std::fs::read_to_string(self.home.join("manager.log")).unwrap_or_default()
        }
    }

    impl Drop for LegacyHome {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    type Migrating = Option<crate::hosted::session_migration::Migration>;

    /// A daemon start, in the order `spawn_session_gc` takes: find the legacy
    /// directories, then agent GC.
    async fn start_legacy(home: &std::path::Path) -> (Shared, Migrating) {
        let state = daemon_over(home);
        let migration = Some(crate::hosted::session_migration::Migration::discover(home));
        agent_gc(&state, 60 * 86_400_000).await;
        (state, migration)
    }

    async fn agent_gc(state: &Shared, archive_retention_ms: u64) {
        let day = 86_400_000;
        run_agent_gc(state, day, Some(archive_retention_ms)).await;
    }

    #[tokio::test]
    async fn a_claimed_session_file_survives_eviction_migration_and_the_archive_sweep() {
        let legacy = LegacyHome::new("claimed");
        let recent = legacy.child("ch_0000000a", true, 2);
        let old = legacy.child("ch_0000000b", true, 61);
        let sibling = legacy.child("ch_0000000c", false, 2);

        let (state, mut migration) = start_legacy(&legacy.home).await;
        assert!(record_ids(&legacy.home).is_empty(), "all three evicted");
        run_session_migration(&state, &mut migration, usize::MAX).await;
        assert!(!sibling.exists() && legacy.archived(&sibling).exists());
        agent_gc(&state, 0).await;

        legacy.assert_kept(&recent, "ch_0000000a");
        legacy.assert_kept(&old, "ch_0000000b");
        assert!(!legacy.archived(&sibling).exists(), "expired archive stays");
    }

    #[tokio::test]
    async fn an_unreadable_claimed_set_stops_migration_and_archive_deletion() {
        let legacy = LegacyHome::new("corrupt");
        let claimed = legacy.child("ch_0000000a", true, 2);
        let unclaimed = legacy.child("ch_0000000c", false, 2);
        let orphan = legacy.home.join("agents/sessions/2026_ch_0000000d.jsonl");
        std::fs::create_dir_all(orphan.parent().unwrap()).unwrap();
        std::fs::write(&orphan, "orphan").unwrap();
        set_age(&orphan, 61 * 86_400_000);
        std::fs::write(legacy.home.join("claimed-sessions.json"), "[\"trunc").unwrap();

        let (state, mut migration) = start_legacy(&legacy.home).await;
        run_session_migration(&state, &mut migration, usize::MAX).await;
        agent_gc(&state, 0).await;

        legacy.assert_kept(&claimed, "ch_0000000a");
        legacy.assert_kept(&unclaimed, "ch_0000000c");
        assert!(orphan.exists(), "an archive was deleted blind");
        assert_eq!(
            record_ids(&legacy.home),
            ["ch_0000000a"],
            "the record is the only copy of the claim"
        );
        let log = legacy.log();
        assert!(log.contains("session migration skipped"), "{log}");
        assert!(log.contains("session archives kept"), "{log}");

        // Repaired: the same daemon carries on.
        std::fs::remove_file(legacy.home.join("claimed-sessions.json")).unwrap();
        run_session_migration(&state, &mut migration, usize::MAX).await;
        agent_gc(&state, 60 * 86_400_000).await;
        assert!(legacy.archived(&unclaimed).exists());
        assert!(!orphan.exists());
        legacy.assert_kept(&claimed, "ch_0000000a");
    }

    #[tokio::test]
    async fn a_claim_made_at_runtime_outlives_its_record_across_restarts() {
        let legacy = LegacyHome::new("runtime-claim");
        let claimed = legacy.child("ch_0000000a", false, 2);
        let sibling = legacy.child("ch_0000000c", false, 2);
        // Fresh enough to be loaded, and claimable.
        for id in ["ch_0000000a", "ch_0000000c"] {
            let record = legacy.home.join(format!("agents/{id}.json"));
            let mut v: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
            v["idle_since"] = serde_json::json!(now_ms());
            std::fs::write(&record, v.to_string()).unwrap();
            set_age(&record, 60_000);
        }
        let (state, _) = start_legacy(&legacy.home).await;
        {
            let st = state.lock().unwrap();
            let file = claimed.to_str().unwrap();
            assert!(st.hosted.claim_owner(7, "owner", Some(file)).is_some());
            st.hosted.drop_conn(7);
            let evicted = st.hosted.evict_parked_for_gc(0, 0, 0, now_ms());
            assert_eq!(evicted, ["ch_0000000a", "ch_0000000c"]);
        }
        drop(state);

        let (state, mut migration) = start_legacy(&legacy.home).await;
        run_session_migration(&state, &mut migration, usize::MAX).await;

        legacy.assert_kept(&claimed, "ch_0000000a");
        assert!(legacy.archived(&sibling).exists());
    }

    /// What a user's pi says first, through the real registration, and the
    /// connection closed again.
    fn pi_opens_and_leaves(state: &Shared, session: &str, file: &std::path::Path) {
        let (tx, _rx) = mpsc::channel(8);
        let writer = tokio::spawn(std::future::pending::<()>()).abort_handle();
        let (conn_id, _) = register_conn(
            state,
            &tx,
            &Arc::new(Notify::new()),
            &Written::default(),
            &writer,
            ClientKind::Extension,
            Some(session.into()),
            Some(std::process::id()),
            HelloInfo {
                cwd: None,
                extension_version: None,
                protocol: Some(PROTOCOL),
                role: ConnRole::Parent,
                child_id: None,
                token: None,
                session_file: Some(file.to_string_lossy().into_owned()),
                pi_version: None,
            },
        )
        .unwrap();
        remove_conn(&mut state.lock().unwrap(), conn_id, "closed");
    }

    fn in_claimed_set(home: &std::path::Path, file: &std::path::Path) -> bool {
        let set: Vec<PathBuf> = std::fs::read(home.join("claimed-sessions.json"))
            .ok()
            .map(|b| serde_json::from_slice(&b).unwrap())
            .unwrap_or_default();
        set.contains(&file.canonicalize().unwrap())
    }

    /// The daemon accepts as soon as it is built, before any sweep or
    /// migration pass, and by then it no longer loads an expired record.
    #[tokio::test]
    async fn a_hello_before_the_first_sweep_claims_a_legacy_child_file() {
        let legacy = LegacyHome::new("early-hello");
        let mine = legacy.child("ch_0000000a", false, 61);
        let sibling = legacy.child("ch_0000000c", false, 2);
        let state = daemon_over(&legacy.home);

        pi_opens_and_leaves(&state, "ch_0000000a", &mine);

        assert!(in_claimed_set(&legacy.home, &mine), "{}", legacy.log());
        let mut migration = Some(crate::hosted::session_migration::Migration::discover(
            &legacy.home,
        ));
        agent_gc(&state, 60 * 86_400_000).await;
        run_session_migration(&state, &mut migration, usize::MAX).await;
        agent_gc(&state, 0).await;
        legacy.assert_kept(&mine, "ch_0000000a");
        assert!(!sibling.exists(), "the unclaimed sibling was not migrated");
        assert!(!legacy.archived(&sibling).exists(), "expired archive stays");
    }

    /// Recognised by its name alone: nothing knows this directory yet.
    #[tokio::test]
    async fn a_hello_claims_a_child_file_in_a_directory_nothing_knows() {
        let legacy = LegacyHome::new("unknown-dir");
        let dir = legacy.home.join("elsewhere");
        std::fs::create_dir_all(&dir).unwrap();
        let mine = dir.join("2026-01-01_ch_0000000a.jsonl");
        let plain = dir.join("2026-01-01_0199aaaa.jsonl");
        std::fs::write(&mine, "conversation").unwrap();
        std::fs::write(&plain, "conversation").unwrap();
        let state = daemon_over(&legacy.home);

        pi_opens_and_leaves(&state, "ch_0000000a", &mine);
        pi_opens_and_leaves(&state, "s-plain", &plain);

        assert!(in_claimed_set(&legacy.home, &mine));
        assert!(!in_claimed_set(&legacy.home, &plain));
    }

    /// The directories are known before the first connection is accepted.
    #[tokio::test]
    async fn legacy_directories_are_found_while_the_records_load() {
        let legacy = LegacyHome::new("discover-at-load");
        let file = legacy.child("ch_0000000a", false, 61);
        let _state = daemon_over(&legacy.home);

        let found: Vec<PathBuf> = std::fs::read(legacy.home.join("session-migration.json"))
            .ok()
            .map(|b| serde_json::from_slice(&b).unwrap())
            .unwrap_or_default();
        assert_eq!(found, [file.parent().unwrap().to_path_buf()]);
    }

    /// 64 parked children of `s1` and an older one another session had
    /// claimed from it when the daemon stopped.
    fn over_cap_with_a_claimed_child(tag: &str) -> (PathBuf, Vec<String>) {
        let home = gc_home(tag);
        let base = now_ms() - 3_600_000;
        let own: Vec<String> = (1..=64).map(|i| format!("ch_{i:08x}")).collect();
        for (i, id) in own.iter().enumerate() {
            parked_record(&home, id, "s1", base + 1_000 + i as u64);
        }
        parked_record(&home, "ch_ffffffff", "claimer", base);
        let record = home.join("agents/ch_ffffffff.json");
        let mut v = json_at(&record);
        v["claimed_from"] = serde_json::json!("s1");
        v["claimed"] = serde_json::json!(true);
        std::fs::write(&record, v.to_string()).unwrap();
        set_age(&record, 60_000);
        (home, own)
    }

    fn json_at(path: &std::path::Path) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn a_returned_claim_counts_against_its_original_parent_on_disk() {
        let (home, own) = over_cap_with_a_claimed_child("returned-cap");
        let state = daemon_over(&home);
        let day = 86_400_000;
        run_agent_gc(&state, day, Some(60 * day)).await;
        assert_eq!(record_ids(&home), own);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Also when the caps leave it unloaded; and writing it does not make it
    /// look just written to the sweep.
    #[test]
    fn a_returned_claim_is_written_back_as_the_records_load() {
        let (home, _) = over_cap_with_a_claimed_child("returned-written");
        let record = home.join("agents/ch_ffffffff.json");
        let written = || std::fs::metadata(&record).unwrap().modified().unwrap();
        let before = written();
        let state = daemon_over(&home);

        let v = json_at(&record);
        assert_eq!(v["parent_session"], "s1", "{v}");
        assert!(v.get("claimed_from").is_none(), "{v}");
        assert_eq!(v["claimed"], true, "{v}");
        assert_eq!(written(), before);
        let loaded = state.lock().unwrap().hosted.all_ids();
        assert!(!loaded.contains("ch_ffffffff"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_record_rewritten_between_the_disk_scan_and_its_commit_survives() {
        let home = gc_home("record-commit");
        let day = 86_400_000;
        let old = now_ms() - 25 * 3_600_000;
        let [again, running, prompted, gone] =
            ["ch_0000000a", "ch_0000000b", "ch_0000000c", "ch_0000000d"];
        let record = |id: &str| home.join(format!("agents/{id}.json"));
        let prompt = |id: &str| home.join(format!("agents/prompts/{id}.md"));
        std::fs::create_dir_all(home.join("agents/prompts")).unwrap();
        for id in [again, running, prompted, gone] {
            parked_record(&home, id, "s1", old);
            std::fs::write(prompt(id), "prompt").unwrap();
            // Old enough to go with its record (the orphan grace).
            set_age(&prompt(id), 3_600_000);
        }
        let state = daemon_over(&home);
        let chosen =
            crate::gc::scan_agent_records_at(&home, &HashSet::new(), day, 64, 256, now_ms(), true);
        assert_eq!(chosen.len(), 4);

        let hosted = state.lock().unwrap().hosted.clone();
        parked_record(&home, again, "a-new-parent", now_ms());
        std::fs::write(prompt(again), "the new prompt").unwrap();
        hosted.insert_warm_for_test(running, "s1");
        // Written for a spawn that has not reached the daemon yet.
        std::fs::write(prompt(prompted), "the new prompt").unwrap();

        assert_eq!(hosted.commit_record_removals(&chosen), [gone]);
        assert_eq!(json_at(&record(again))["parent_session"], "a-new-parent");
        let text = |id: &str| std::fs::read_to_string(prompt(id)).ok();
        assert_eq!(text(again).as_deref(), Some("the new prompt"));
        assert!(record(running).is_file());
        assert_eq!(text(running).as_deref(), Some("prompt"));
        assert!(record(prompted).is_file());
        assert_eq!(text(prompted).as_deref(), Some("the new prompt"));
        assert!(!record(gone).exists() && !prompt(gone).exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    /// An archived session file last written an hour ago.
    fn archived_session(home: &std::path::Path, name: &str) -> PathBuf {
        let path = home.join("agents/sessions").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{}\n").unwrap();
        set_age(&path, 3_600_000);
        path
    }

    /// A child that is starting or being resumed has no `session_file` yet;
    /// its file is known by the id in its name.
    #[tokio::test]
    async fn the_archive_sweep_keeps_the_files_of_a_child_in_memory() {
        let home = gc_home("sweep-starting");
        let state = daemon_over(&home);
        state
            .lock()
            .unwrap()
            .hosted
            .insert_warm_for_test("ch_0000000a", "s1");
        let mine = archived_session(&home, "2026_ch_0000000a.jsonl");
        let other = archived_session(&home, "2026_ch_0000000b.jsonl");
        agent_gc(&state, 0).await;
        assert!(mine.exists());
        assert!(!other.exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn the_archive_sweep_leaves_a_just_written_file_at_zero_retention() {
        let home = gc_home("sweep-fresh");
        let state = daemon_over(&home);
        let old = archived_session(&home, "2026_ch_0000000a.jsonl");
        let fresh = archived_session(&home, "2026_ch_0000000b.jsonl");
        set_age(&fresh, 0);
        agent_gc(&state, 0).await;
        assert!(fresh.exists());
        assert!(!old.exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A pi and a record may spell the home through a symlink.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_archive_sweep_matches_files_across_symlinked_spellings() {
        let home = gc_home("sweep-links");
        let link = home.join("link");
        std::os::unix::fs::symlink(&home, &link).unwrap();
        let open = archived_session(&home, "open.jsonl");
        let referenced = archived_session(&home, "referenced.jsonl");
        let neither = archived_session(&home, "neither.jsonl");
        parked_record(&home, "ch_0000000a", "s1", now_ms());
        let record = home.join("agents/ch_0000000a.json");
        let mut v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
        v["session_file"] = serde_json::json!(link.join("agents/sessions/referenced.jsonl"));
        std::fs::write(&record, v.to_string()).unwrap();
        let state = daemon_over(&home);
        state
            .lock()
            .unwrap()
            .hosted
            .session_opened(7, link.join("agents/sessions/open.jsonl").to_str().unwrap());
        agent_gc(&state, 0).await;
        assert!(open.exists(), "open file");
        assert!(referenced.exists(), "referenced file");
        assert!(!neither.exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_file_protected_after_the_scan_survives_the_commit() {
        let home = gc_home("sweep-commit");
        let state = daemon_over(&home);
        let opened = archived_session(&home, "opened.jsonl");
        let resumed = archived_session(&home, "2026_ch_0000000a.jsonl");
        let written = archived_session(&home, "written.jsonl");
        let idle = archived_session(&home, "idle.jsonl");
        let found = crate::gc::scan_subagent_sessions(&home, 1_000);
        assert_eq!(found.len(), 4, "{found:?}");

        let hosted = state.lock().unwrap().hosted.clone();
        hosted.open_session(7, opened.to_str().unwrap(), true, None);
        hosted.insert_warm_for_test("ch_0000000a", "s1");
        set_age(&written, 0);

        assert_eq!(
            hosted.commit_archive_removals(&found, 1_000, usize::MAX),
            Ok(1)
        );
        assert!(opened.exists() && resumed.exists() && written.exists());
        assert!(!idle.exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Agent records and transcripts belong to the extension: GC removes a
    /// session directory whole or not at all.
    #[tokio::test]
    async fn gc_removes_no_file_under_a_kept_sessions_agents() {
        let home = gc_home("agent-files");
        let dir = home.join("sessions/s1/agents");
        std::fs::create_dir_all(&dir).unwrap();
        let mut written = Vec::new();
        for i in 0..1_100 {
            let id = format!("ch_{i:08x}");
            let record = serde_json::json!({
                "child_id": id, "session_id": "s1", "status": "completed",
                "started_at": 1, "ended_at": 2, "wake_due": false,
            });
            std::fs::write(dir.join(format!("{id}.json")), record.to_string()).unwrap();
            std::fs::write(dir.join(format!("{id}.jsonl")), "{}\n").unwrap();
            written.extend([format!("{id}.json"), format!("{id}.jsonl")]);
        }
        let state = daemon_over(&home);
        let day = 86_400_000;
        run_session_gc(&state, day, day, usize::MAX).await;
        agent_gc(&state, 60 * day).await;
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().into_string().unwrap())
            .collect();
        left.sort();
        written.sort();
        assert_eq!(left, written);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A pi can be alive and writing without a connection; `owner.json` says so.
    #[test]
    fn session_removal_spares_a_session_whose_owner_is_alive() {
        let (program, args): (&str, &[&str]) = if cfg!(windows) {
            ("cmd", &["/C", "exit"])
        } else {
            ("true", &[])
        };
        let mut child = crate::sys::command_std(program).args(args).spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let (state, found, since) =
            gc_fixture("owner", &["absent", "dead", "garbled", "live", "unchecked"]);
        let mut st = state.lock().unwrap();
        let owner = |sid: &str, text: String| {
            std::fs::write(st.home.join("sessions").join(sid).join("owner.json"), text).unwrap();
        };
        let marker = |pid: u64| {
            serde_json::json!({"pid": pid, "started_at": 1, "extension_version": "t"}).to_string()
        };
        owner("live", marker(std::process::id().into()));
        owner("dead", marker(dead.into()));
        owner("garbled", "{\"pid\":".into());
        owner("unchecked", marker(u64::MAX));

        let removed = commit_session_removals(&mut st, &found, since);

        assert_eq!(removed, ["absent", "dead", "garbled"]);
        for sid in ["live", "unchecked"] {
            assert!(st.home.join("sessions").join(sid).is_dir(), "{sid}");
            assert!(st.sessions.contains_key(sid), "{sid}");
        }
        let _ = std::fs::remove_dir_all(&st.home);
    }

    /// A gone session with one finished agent record, owned by `pid`.
    fn gone_session(home: &std::path::Path, sid: &str, pid: u32) {
        let dir = home.join("sessions").join(sid);
        std::fs::create_dir_all(dir.join("agents")).unwrap();
        write_agent_record(&dir, false);
        crate::gc::age_dir(&dir.join("agents"));
        let owner = serde_json::json!({"pid": pid, "started_at": 1, "extension_version": "t"});
        std::fs::write(dir.join("owner.json"), owner.to_string()).unwrap();
    }

    /// Replaced atomically, as the extension writes it.
    fn write_agent_record(session: &std::path::Path, wake_due: bool) {
        let record = serde_json::json!({"status": "completed", "wake_due": wake_due});
        let tmp = session.join("agents/.ch_0000000a.tmp");
        std::fs::write(&tmp, record.to_string()).unwrap();
        std::fs::rename(tmp, session.join("agents/ch_0000000a.json")).unwrap();
    }

    fn dead_pid() -> u32 {
        let (program, args): (&str, &[&str]) = if cfg!(windows) {
            ("cmd", &["/C", "exit"])
        } else {
            ("true", &[])
        };
        let mut child = crate::sys::command_std(program).args(args).spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    fn scan_gone(home: &std::path::Path) -> (Shared, Vec<crate::gc::Candidate>, u64) {
        let state = daemon_over(home);
        let since = state.lock().unwrap().activity_seq;
        let found = crate::gc::scan_tiered(home, &HashSet::new(), 0, 0, &mut Default::default());
        (state, found, since)
    }

    /// The teardown of a pi: the wake is recorded, then the owner marker
    /// goes. Both can fall between the scan and the commit of its session.
    #[test]
    fn a_session_owned_at_scan_is_not_removed_when_its_teardown_records_a_wake() {
        let home = gc_home("wake-teardown");
        let dead = dead_pid();
        gone_session(&home, "a-first", dead);
        gone_session(&home, "z-last", std::process::id());
        let last = home.join("sessions/z-last");
        let (state, found, since) = scan_gone(&home);
        let (first, rest) = found.split_at(1);

        let mut st = state.lock().unwrap();
        let mut removed = commit_session_removals(&mut st, first, since);
        write_agent_record(&last, true);
        std::fs::remove_file(last.join("owner.json")).unwrap();
        removed.extend(commit_session_removals(&mut st, rest, since));

        assert_eq!(removed, ["a-first"]);
        assert!(last.join("agents/ch_0000000a.json").is_file());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_wake_recorded_between_scan_and_commit_spares_the_session() {
        let home = gc_home("wake-late");
        let dead = dead_pid();
        gone_session(&home, "owes", dead);
        gone_session(&home, "unchanged", dead);
        let (state, found, since) = scan_gone(&home);
        let ids: Vec<&str> = found.iter().map(|c| c.sid.as_str()).collect();
        assert_eq!(ids, ["owes", "unchanged"]);

        write_agent_record(&home.join("sessions/owes"), true);
        let removed = commit_session_removals(&mut state.lock().unwrap(), &found, since);

        assert_eq!(removed, ["unchanged"]);
        assert!(home.join("sessions/owes/agents/ch_0000000a.json").is_file());
        assert!(!home.join("sessions/unchanged").exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn committing_a_session_removal_reads_no_agent_record() {
        let home = gc_home("commit-reads");
        let dead = dead_pid();
        for sid in ["a", "b", "c"] {
            gone_session(&home, sid, dead);
        }
        let (state, found, since) = scan_gone(&home);
        let reads = || crate::gc::RECORD_READS.with(std::cell::Cell::get);
        let before = reads();
        assert!(before > 0, "the scan reads the records");

        let removed = commit_session_removals(&mut state.lock().unwrap(), &found, since);

        assert_eq!(removed, ["a", "b", "c"]);
        assert_eq!(reads(), before);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// File times are too coarse to show a second write this close.
    #[test]
    fn a_session_whose_records_were_just_written_waits_for_a_later_sweep() {
        let home = gc_home("commit-fresh");
        gone_session(&home, "s", dead_pid());
        let agents = home.join("sessions/s/agents");
        write_agent_record(&home.join("sessions/s"), false);
        let (state, found, since) = scan_gone(&home);
        assert!(commit_session_removals(&mut state.lock().unwrap(), &found, since).is_empty());
        assert!(agents.is_dir());

        crate::gc::age_dir(&agents);
        let found = crate::gc::scan_tiered(&home, &HashSet::new(), 0, 0, &mut Default::default());
        let removed = commit_session_removals(&mut state.lock().unwrap(), &found, since);
        assert_eq!(removed, ["s"]);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The scan and a whole reconnect can fall in one millisecond.
    #[tokio::test]
    async fn session_removal_spares_a_visit_at_the_instant_of_the_scan() {
        let (state, found, since) = gc_fixture("instant", &["sess", "gone"]);
        let writer = tokio::spawn(std::future::pending::<()>()).abort_handle();
        let (tx, _rx) = mpsc::channel(8);
        install_test_session(&state, tx, writer);
        let mut st = state.lock().unwrap();
        remove_conn(&mut st, 1, "closed");
        // Whatever the clock says: here, that the visit is long past.
        st.sessions.get_mut("sess").unwrap().last_seen = 0;

        assert_eq!(commit_session_removals(&mut st, &found, since), ["gone"]);
        let _ = std::fs::remove_dir_all(&st.home);
    }

    /// A session directory holding one agent record, last touched `age_ms` ago.
    #[cfg(unix)]
    fn agent_session(home: &std::path::Path, sid: &str, status: &str, wake_due: bool, age_ms: u64) {
        let dir = home.join("sessions").join(sid);
        let agents = dir.join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        let record = agents.join("ch_0000000a.json");
        let body = serde_json::json!({"status": status, "wake_due": wake_due});
        std::fs::write(&record, body.to_string()).unwrap();
        let at = std::time::SystemTime::now() - Duration::from_millis(age_ms);
        for path in [record, agents, dir] {
            std::fs::File::open(path).unwrap().set_modified(at).unwrap();
        }
    }

    #[cfg(unix)]
    fn session_ids(home: &std::path::Path) -> Vec<String> {
        let mut ids: Vec<String> = std::fs::read_dir(home.join("sessions"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().into_string().unwrap())
            .collect();
        ids.sort();
        ids
    }

    /// One session GC and one agent GC, the latter with an archive retention
    /// of zero when `no_archive` says so (in the config too).
    #[cfg(unix)]
    async fn gc_tick(home: &std::path::Path, retention_ms: u64, no_archive: bool) {
        let day = 86_400_000;
        if no_archive {
            std::fs::write(
                home.join("config.json"),
                r#"{"subagentSessionRetention":"0s"}"#,
            )
            .unwrap();
        }
        let state = daemon_over(home);
        run_session_gc(&state, retention_ms, retention_ms, usize::MAX).await;
        agent_gc(&state, if no_archive { 0 } else { 60 * day }).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_session_cap_neither_removes_nor_counts_an_owed_wake() {
        for no_archive in [false, true] {
            let home = gc_home("wake-cap");
            agent_session(&home, "flagged", "completed", true, 600_000);
            let plain = crate::gc::MAX_RETAINED_SESSIONS + 1;
            for i in 0..plain {
                let age = 500_000 - 10 * i as u64;
                agent_session(&home, &format!("s{i:05}"), "completed", false, age);
            }

            gc_tick(&home, 86_400_000, no_archive).await;

            let mut kept: Vec<String> = (1..plain).map(|i| format!("s{i:05}")).collect();
            kept.insert(0, "flagged".into());
            assert_eq!(kept.len(), crate::gc::MAX_RETAINED_SESSIONS + 1);
            assert_eq!(session_ids(&home), kept, "no_archive {no_archive}");
            let _ = std::fs::remove_dir_all(&home);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn retention_spares_only_a_finished_agents_owed_wake() {
        for no_archive in [false, true] {
            let home = gc_home("wake-ttl");
            for (sid, status, wake_due) in [
                ("completed", "completed", true),
                ("failed", "failed", true),
                ("interrupted", "interrupted", true),
                ("delivered", "completed", false),
                ("running", "running", true),
            ] {
                agent_session(&home, sid, status, wake_due, 120_000);
            }

            gc_tick(&home, 60_000, no_archive).await;

            assert_eq!(
                session_ids(&home),
                ["completed", "failed", "interrupted"],
                "no_archive {no_archive}"
            );
            let _ = std::fs::remove_dir_all(&home);
        }
    }

    /// What a connection receives for one `agent_rpc` record.
    fn delivered_record(record: serde_json::Value) -> (usize, serde_json::Value) {
        let frame = encode_bounded_event(&EventKind::AgentRpc {
            child_id: "ch_0000000a".into(),
            record,
        });
        let event: serde_json::Value = serde_json::from_slice(&frame.bytes).unwrap();
        (frame.bytes.len(), event["record"].clone())
    }

    /// The extension pairs a tool's end with its start by `toolCallId`.
    #[test]
    fn a_trimmed_agent_event_keeps_its_lifecycle_fields() {
        let big = "x".repeat(MAX_FRAME_SIZE as usize);
        let call = "call_".repeat(100);
        let (len, record) = delivered_record(serde_json::json!({
            "type": "tool_execution_end", "toolCallId": call, "toolName": "read",
            "isError": true, "args": {"path": "/a"},
            "result": {"content": [{"type": "text", "text": big}]},
        }));
        assert!(len <= MAX_FRAME_SIZE as usize, "{len}");
        assert_eq!(record["type"], "tool_execution_end");
        assert_eq!(record["toolCallId"], serde_json::json!(call));
        assert_eq!(record["toolName"], "read");
        assert_eq!(record["isError"], true);
        assert_eq!(record["args"], serde_json::json!({"path": "/a"}));
        assert_eq!(record["payload_truncated"], true);

        // Too many parts for any per-string cut to be enough.
        let parts: Vec<_> = (0..200_000)
            .map(|_| serde_json::json!({"type": "text", "text": "y".repeat(40)}))
            .collect();
        let (len, record) = delivered_record(serde_json::json!({
            "type": "message_end",
            "message": {
                "role": "assistant", "stopReason": "error", "errorMessage": "boom",
                "usage": {"input": 7, "output": 9}, "content": parts,
            },
        }));
        assert!(len <= MAX_FRAME_SIZE as usize, "{len}");
        assert_eq!(record["type"], "message_end");
        assert_eq!(record["message"]["role"], "assistant");
        assert_eq!(record["message"]["stopReason"], "error");
        assert_eq!(record["message"]["errorMessage"], "boom");
        assert_eq!(record["message"]["usage"]["output"], 9);
        assert_eq!(record["payload_truncated"], true);

        let small = serde_json::json!({"type": "tool_execution_end", "toolCallId": "c"});
        assert_eq!(delivered_record(small.clone()).1, small);
    }

    /// A child's record arrives as deep as the parser lets one be, and every
    /// level of `message` may claim an identity of its own.
    #[test]
    fn a_trimmed_agent_event_fits_however_deep_its_messages_go() {
        // Six bytes each once escaped, so no cut by length bounds the frame.
        let id = "\u{1}".repeat(EVENT_ID_MAX_BYTES);
        let mut level = serde_json::Map::new();
        for key in ["type", "id", "role", "toolCallId", "toolName", "stopReason"] {
            level.insert(key.into(), id.clone().into());
        }
        let level = serde_json::Value::Object(level).to_string();
        let open = level.trim_end_matches('}');
        let nested = |levels: usize| {
            let line = format!(
                "{}{level}{}",
                format!("{open},\"message\":").repeat(levels - 1),
                "}".repeat(levels - 1)
            );
            serde_json::from_str::<serde_json::Value>(&line)
        };
        assert!(nested(128).is_err(), "the input can be deeper than tested");

        let frame = encode_bounded_event(&EventKind::AgentRpc {
            child_id: "ch_0000000a".into(),
            record: nested(127).unwrap(),
        });

        let len = frame.bytes.len();
        assert!(len <= MAX_FRAME_SIZE as usize, "{len}");
        let event: serde_json::Value = serde_json::from_slice(&frame.bytes).unwrap();
        let record = &event["record"];
        assert_eq!(record["payload_truncated"], true);
        assert!(record["message"]["role"]
            .as_str()
            .is_some_and(|role| role.starts_with('\u{1}')));
    }

    /// Whatever any field of an event holds, a client gets a frame it can
    /// read, naming what the event is about.
    #[test]
    fn every_event_fits_a_frame_whatever_its_fields_hold() {
        // Six bytes each once escaped, and past the limit on its own.
        let big = "\u{1}".repeat(MAX_FRAME_SIZE as usize / 4);
        let text = || big.clone();
        let some = || Some(big.clone());
        let child = ["child_id"];
        let task = ["task_id"];
        let cases: Vec<(EventKind, &[&str])> = vec![
            (
                EventKind::TaskStarted {
                    task_id: text(),
                    kind: TaskKind::Shell,
                    command: text(),
                    pid: 1,
                    ts: 1,
                    origin: Some(crate::proto::Origin {
                        via: text(),
                        child_id: some(),
                        run_id: some(),
                    }),
                },
                &["task_id", "/origin/child_id"],
            ),
            (
                EventKind::Output {
                    task_id: text(),
                    chunk: text(),
                    next_cursor: 1,
                    monitor_records: None,
                    monitor_records_dropped: None,
                },
                &task,
            ),
            (
                EventKind::TaskExited {
                    task_id: text(),
                    exit_code: None,
                    signal: some(),
                    duration_ms: 1,
                    output_path: text(),
                    output_size: 1,
                    ts: 1,
                    end_reason: some(),
                },
                &task,
            ),
            (
                EventKind::AgentRpc {
                    child_id: text(),
                    record: serde_json::json!({"type": "message_end", "text": text()}),
                },
                &child,
            ),
            (
                EventKind::AgentState {
                    child_id: text(),
                    residency: text(),
                    activity: text(),
                    driver: text(),
                    pid: 1,
                    session_file: some(),
                    cache_expires_at: None,
                    session_id: some(),
                    cache_lifetime_ms: None,
                    pi_version: some(),
                    had_turn: true,
                },
                &child,
            ),
            (
                EventKind::AgentCommsEvent {
                    child_id: text(),
                    request_id: text(),
                    reason: text(),
                    message: text(),
                    name: text(),
                },
                &["child_id", "request_id"],
            ),
            (
                EventKind::AgentDetach {
                    child_id: text(),
                    name: text(),
                    last_text: text(),
                },
                &child,
            ),
            (
                EventKind::AgentUi {
                    child_id: text(),
                    request: serde_json::json!({"id": text(), "method": text()}),
                },
                &["child_id", "/request/id"],
            ),
        ];

        let mut wrong = Vec::new();
        for (event, routes) in cases {
            let frame = encode_bounded_event(&event);
            let sent: serde_json::Value = serde_json::from_slice(&frame.bytes).unwrap();
            let name = sent["event"].as_str().unwrap().to_string();
            if frame.bytes.len() > MAX_FRAME_SIZE as usize {
                wrong.push(format!("{name}: {} bytes", frame.bytes.len()));
            }
            for route in routes {
                let id = match route.starts_with('/') {
                    true => sent.pointer(route),
                    false => sent.get(route),
                };
                let id = id.and_then(|v| v.as_str()).unwrap_or_default();
                if !(id.len() > 4000 && big.starts_with(id.trim_end_matches('…'))) {
                    wrong.push(format!("{name}: {route} lost"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The fallback for a dialog names it, however long its names are.
    #[test]
    fn a_trimmed_ui_request_fits_whatever_it_is_named() {
        let big = "x".repeat(MAX_FRAME_SIZE as usize);

        let frame = encode_bounded_event(&EventKind::AgentUi {
            child_id: "ch_0000000a".into(),
            request: serde_json::json!({"id": big, "method": big}),
        });

        let len = frame.bytes.len();
        assert!(len <= MAX_FRAME_SIZE as usize, "{len}");
        let event: serde_json::Value = serde_json::from_slice(&frame.bytes).unwrap();
        assert_eq!(event["request"]["truncated"], true);
        let id = event["request"]["id"].as_str().expect("id");
        assert!(big.starts_with(id.trim_end_matches('…')) && id.len() > 4000);
    }

    /// However large the payload, and wherever in it: the event still says
    /// what it is and of which call.
    #[test]
    fn a_trimmed_agent_event_keeps_its_identity_whatever_the_payload_holds() {
        let big = "x".repeat(MAX_FRAME_SIZE as usize);
        let many: Vec<_> = (0..200_000).map(|i| format!("{i:032}")).collect();
        for args in [
            serde_json::json!({"id": big}),
            serde_json::json!({"usage": {"all": many}}),
            serde_json::json!({"type": many, "toolName": {"deeper": big}}),
        ] {
            let (len, record) = delivered_record(serde_json::json!({
                "type": "tool_execution_end", "toolCallId": "call_1", "toolName": "read",
                "isError": true, "args": args,
            }));
            assert!(len <= MAX_FRAME_SIZE as usize, "{len}");
            assert_eq!(record["type"], "tool_execution_end");
            assert_eq!(record["toolCallId"], "call_1");
            assert_eq!(record["toolName"], "read");
            assert_eq!(record["isError"], true);
        }

        // An identifier too long to carry is cut, not dropped.
        let (len, record) = delivered_record(serde_json::json!({
            "type": "message_end",
            "toolCallId": big,
            "message": {
                "role": "toolResult", "toolCallId": "call_2", "toolName": big,
                "stopReason": "stop", "usage": {"output": 9},
                "content": [{"type": "text", "id": big}],
            },
        }));
        assert!(len <= MAX_FRAME_SIZE as usize, "{len}");
        assert_eq!(record["type"], "message_end");
        let cut = record["toolCallId"].as_str().expect("toolCallId");
        assert!(cut.len() <= 4096, "{}", cut.len());
        assert!(cut.len() > 4000 && big.starts_with(cut.trim_end_matches('…')));
        assert_eq!(record["message"]["role"], "toolResult");
        assert_eq!(record["message"]["toolCallId"], "call_2");
        assert_eq!(record["message"]["stopReason"], "stop");
        assert_eq!(record["message"]["usage"]["output"], 9);
        assert!(record["message"]["toolName"]
            .as_str()
            .is_some_and(|n| n.len() <= 4096));
    }

    /// As `top` reads a frame, and as the protocol's own type: both give up
    /// past 127 levels.
    fn readable(frame: &OutFrame) -> Result<serde_json::Value, String> {
        let len = frame.bytes.len();
        if len > MAX_FRAME_SIZE as usize {
            return Err(format!("{len} bytes"));
        }
        serde_json::from_slice::<crate::proto::Event>(&frame.bytes).map_err(|e| e.to_string())?;
        serde_json::from_slice(&frame.bytes).map_err(|e| e.to_string())
    }

    /// `levels` objects, each the `message` of the one before, as a child's
    /// line is parsed.
    fn nested_messages(level: serde_json::Value, levels: usize) -> serde_json::Value {
        let level = level.to_string();
        let open = level.trim_end_matches('}');
        let line = format!(
            "{}{level}{}",
            format!("{open},\"message\":").repeat(levels - 1),
            "}".repeat(levels - 1)
        );
        serde_json::from_str(&line).unwrap()
    }

    /// The envelope is a level of its own, so a record as deep as a child's
    /// line may be is one too deep for its reader.
    #[test]
    fn a_frame_is_shallow_enough_to_read_however_deep_its_payload() {
        let kind = |text: String| {
            let mut record = serde_json::json!({"text": text});
            for _ in 0..126 {
                record = serde_json::json!({"type": "message_end", "message": record});
            }
            record
        };
        for text in ["x".repeat(MAX_FRAME_SIZE as usize + 1), "small".into()] {
            let record = kind(text);
            serde_json::from_str::<serde_json::Value>(&record.to_string()).expect("a line");
            let child = || "ch_0000000a".to_string();
            for event in [
                EventKind::AgentRpc {
                    child_id: child(),
                    record: record.clone(),
                },
                EventKind::AgentUi {
                    child_id: child(),
                    request: record.clone(),
                },
            ] {
                let sent = readable(&encode_bounded_event(&event)).expect("readable");
                if let Some(record) = sent.get("record") {
                    assert_eq!(record["payload_truncated"], true);
                    assert_eq!(record["type"], "message_end");
                }
            }
        }
    }

    /// Trimmed to a readable depth, `usage` and all.
    #[test]
    fn a_deep_usage_is_cut_with_the_rest() {
        let mut usage = serde_json::json!(1);
        for _ in 0..125 {
            usage = serde_json::json!({"input": usage});
        }
        let event = EventKind::AgentRpc {
            child_id: "ch_0000000a".into(),
            record: serde_json::json!({"type": "message_end", "message": {
                "role": "assistant", "usage": usage,
                "content": "x".repeat(MAX_FRAME_SIZE as usize),
            }}),
        };
        let sent = readable(&encode_bounded_event(&event)).expect("readable");
        assert_eq!(sent["record"]["message"]["role"], "assistant");
    }

    #[test]
    fn output_with_too_many_records_is_sent_without_them_and_says_so() {
        let record = crate::monitor::MonitorOutputRecord {
            version: 1,
            kind: "line".into(),
            observed_at: 1,
            cursor_start: 0,
            cursor_end: 1,
            preview: "p".repeat(2_000),
            truncated: true,
            fingerprint: None,
            timestamp_fingerprint: None,
        };
        let event: EventKind = serde_json::from_value(serde_json::json!({
            "event": "output", "task_id": "mon_00000001", "chunk": "c".repeat(100_000),
            "next_cursor": 100_000, "monitor_records": vec![record; 3_000],
        }))
        .unwrap();

        // Live output and a watch's replay take the first way, the rest the
        // second.
        for frame in [encode_event(&event), encode_bounded_event(&event)] {
            let sent = readable(&frame).expect("readable");
            assert_eq!(sent.get("monitor_records"), None);
            assert_eq!(sent["monitor_records_dropped"], 3_000);
            // Whole: the client frames the lines from it.
            assert_eq!(sent["chunk"], "c".repeat(100_000));
            assert_eq!(sent["next_cursor"], 100_000);
        }
    }

    #[test]
    fn a_trimmed_record_invents_no_message() {
        let mut level = serde_json::Map::new();
        for key in ["type", "id", "role", "toolCallId", "toolName", "stopReason"] {
            level.insert(key.into(), "\u{1}".repeat(EVENT_ID_MAX_BYTES).into());
        }
        // No kept field of its own, and too much below to carry.
        let (len, record) = delivered_record(serde_json::json!({
            "type": "message_end",
            "message": {"message": nested_messages(level.into(), 100)},
        }));
        assert!(len <= MAX_FRAME_SIZE as usize, "{len}");
        assert_eq!(record["payload_truncated"], true);
        assert_eq!(record.get("message"), None);
    }

    /// Every variant of an event, small and oversized or deep, parses back.
    #[test]
    fn every_event_variant_is_sent_as_a_frame_its_reader_parses() {
        let big = "\u{1}".repeat(MAX_FRAME_SIZE as usize / 4);
        let deep = nested_messages(serde_json::json!({"type": "x"}), 127);
        let mut wrong = Vec::new();
        for text in ["t".to_string(), big] {
            let t = || text.clone();
            let mut events = vec![
                serde_json::json!({"event": "task_started", "task_id": t(), "kind": "shell",
                    "command": t(), "pid": 1, "ts": 1, "origin": {"via": t()}}),
                serde_json::json!({"event": "output", "task_id": t(), "chunk": t(),
                    "next_cursor": 1, "monitor_records": []}),
                serde_json::json!({"event": "task_exited", "task_id": t(), "exit_code": 0,
                    "signal": t(), "duration_ms": 1, "output_path": t(), "output_size": 1,
                    "ts": 1, "end_reason": t()}),
                serde_json::json!({"event": "session_rebound"}),
                serde_json::json!({"event": "agent_rpc", "child_id": t(), "record": {"a": t()}}),
                serde_json::json!({"event": "agent_state", "child_id": t(), "residency": t(),
                    "activity": t(), "driver": t(), "pid": 1, "session_file": t()}),
                serde_json::json!({"event": "agent_comms", "child_id": t(), "request_id": t(),
                    "reason": t(), "message": t(), "name": t()}),
                serde_json::json!({"event": "agent_detach", "child_id": t(), "name": t(),
                    "last_text": t()}),
                serde_json::json!({"event": "agent_ui", "child_id": t(),
                    "request": {"id": t(), "method": t()}}),
                serde_json::json!({"event": "intercom_reset"}),
            ];
            // Left whole: one that does not fit is refused to its sender.
            if text.len() == 1 {
                events.push(serde_json::json!({"event": "intercom", "frame": {"type": "deliver"}}));
            }
            events.push(serde_json::json!({"event": "agent_rpc", "child_id": "c",
                "record": null}));
            events.push(serde_json::json!({"event": "agent_ui", "child_id": "c",
                "request": null}));
            for mut event in events {
                let name = event["event"].as_str().unwrap().to_string();
                for payload in ["record", "request"] {
                    if event.get(payload).is_some_and(serde_json::Value::is_null) {
                        event[payload] = deep.clone();
                    }
                }
                let event: EventKind = serde_json::from_value(event).unwrap();
                match readable(&encode_bounded_event(&event)) {
                    Ok(sent) => assert_eq!(sent["event"], name.as_str()),
                    Err(e) => wrong.push(format!("{name}, {} bytes of text: {e}", text.len())),
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A pass that panics is logged and tried again, not abandoned.
    #[tokio::test]
    async fn a_failed_migration_pass_is_retried_on_the_next_tick() {
        let legacy = LegacyHome::new("panic");
        let file = legacy.child("ch_0000000a", false, 2);
        let (state, mut migration) = start_legacy(&legacy.home).await;
        migration.as_mut().unwrap().panic_on_next_pass_for_test();

        run_session_migration(&state, &mut migration, usize::MAX).await;

        assert!(migration.is_some(), "migration abandoned: {}", legacy.log());
        assert!(
            legacy.log().contains("session migration"),
            "{}",
            legacy.log()
        );
        legacy.assert_kept(&file, "ch_0000000a");
        run_session_migration(&state, &mut migration, usize::MAX).await;
        assert!(legacy.archived(&file).exists());
    }

    /// Pruning walks every session; only a session's disconnect pays for it.
    #[tokio::test]
    async fn disconnecting_a_cli_connection_does_not_prune() {
        let state = daemon_over(&gc_home("prune-cli"));
        let writer = tokio::spawn(std::future::pending::<()>()).abort_handle();
        let (tx, _rx) = mpsc::channel(8);
        install_test_session(&state, tx, writer);
        let mut st = state.lock().unwrap();
        let cap = DISCONNECTED_SESSIONS_MEM_MAX;
        for i in 0..cap + 10 {
            st.sessions
                .insert(format!("s{i:04}"), gc_session(None, i as u64));
        }
        let cli = ConnHandle {
            kind: crate::proto::ClientKind::Cli,
            role: ConnRole::Cli,
            child_id: None,
            session_id: None,
            tx: st.conns[&1].tx.clone(),
            die: st.conns[&1].die.clone(),
            written: st.conns[&1].written.clone(),
            writer: st.conns[&1].writer.clone(),
            supervisor: false,
        };
        st.conns.insert(2, cli);

        remove_conn(&mut st, 2, "closed");
        assert_eq!(st.sessions.len(), cap + 11);

        remove_conn(&mut st, 1, "closed");
        assert_eq!(st.sessions.len(), cap);
        assert!(!st.sessions.contains_key("s0000"));
        let _ = std::fs::remove_dir_all(&st.home);
    }

    /// A backlog flushed after its task was collected must not put the id
    /// back into the connection's cursor map.
    #[tokio::test]
    async fn the_writer_keeps_no_cursor_for_a_collected_task() {
        let written: Written = Arc::new(Mutex::new(HashMap::from([("sh_live".to_string(), 1)])));
        let (tx, rx) = mpsc::channel(8);
        for task in ["sh_live", "sh_gone"] {
            let frame = OutFrame::output(Arc::new(b"{}".to_vec()), task, 9);
            assert!(tx.try_send(frame).is_ok());
        }
        drop(tx);
        let live = CountGuard::new(&Default::default());
        writer_task(tokio::io::sink(), rx, written.clone(), live).await;
        assert_eq!(
            *written.lock().unwrap(),
            HashMap::from([("sh_live".to_string(), 9)])
        );
    }

    #[tokio::test]
    async fn session_removal_drops_its_tasks_cursors() {
        let (state, found, since) = gc_fixture("cursors", &["gone"]);
        let writer = tokio::spawn(std::future::pending::<()>()).abort_handle();
        let (tx, _rx) = mpsc::channel(8);
        install_test_session(&state, tx, writer);
        let mut st = state.lock().unwrap();
        gc_task(&mut st, "gone", "sh_gone", TaskStatus::Completed);
        let written = st.conns[&1].written.clone();
        written
            .lock()
            .unwrap()
            .extend([("sh_gone".to_string(), 4), ("sh_other".to_string(), 7)]);

        assert_eq!(commit_session_removals(&mut st, &found, since), ["gone"]);

        assert_eq!(
            *written.lock().unwrap(),
            HashMap::from([("sh_other".to_string(), 7)])
        );
        let _ = std::fs::remove_dir_all(&st.home);
    }

    /// Past the cap, memory drops the disconnected sessions longest unseen.
    #[tokio::test]
    async fn pruning_evicts_the_inactive_sessions_longest_unseen() {
        let home = std::env::temp_dir().join(format!(
            "pi-famulus-prune-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state = Arc::new(Mutex::new(DaemonState::new(
            home.clone(),
            Registry::new(home.clone()),
            false,
        )));
        let writer = tokio::spawn(std::future::pending::<()>()).abort_handle();
        let (tx, _rx) = mpsc::channel(8);
        // A Hello and a disconnect, then `last_seen` as given.
        let visit = |sid: &str, last_seen: u64| {
            install_test_session(&state, tx.clone(), writer.clone());
            let mut st = state.lock().unwrap();
            st.conns.get_mut(&1).unwrap().session_id = Some(sid.into());
            st.sessions.remove("sess");
            st.sessions.insert(sid.into(), gc_session(Some(1), 0));
            remove_conn(&mut st, 1, "closed");
            if let Some(s) = st.sessions.get_mut(sid) {
                s.last_seen = last_seen;
            }
        };
        let cap = DISCONNECTED_SESSIONS_MEM_MAX;
        for i in 0..cap {
            visit(&format!("s{i:04}"), 10 + i as u64);
        }
        // Reconnected and gone again: now the most recently seen of them.
        visit("s0000", 10_000);
        {
            let mut st = state.lock().unwrap();
            st.sessions.insert("live".into(), gc_session(Some(7), 1));
            st.sessions.insert("busy".into(), gc_session(None, 1));
            st.sessions.insert("parent".into(), gc_session(None, 1));
            gc_task(&mut st, "busy", "sh_busy", TaskStatus::Running);
            st.hosted.insert_warm_for_test("ch_warm", "parent");
        }
        for i in 0..3 {
            visit(&format!("new{i}"), 20_000 + i);
        }
        let mut st = state.lock().unwrap();
        prune_disconnected_sessions_locked(&mut st);
        let mut expected: Vec<String> = (4..cap).map(|i| format!("s{i:04}")).collect();
        expected
            .extend(["s0000", "live", "busy", "parent", "new0", "new1", "new2"].map(String::from));
        expected.sort();
        let mut left: Vec<String> = st.sessions.keys().cloned().collect();
        left.sort();
        assert_eq!(left.len(), expected.len());
        assert_eq!(left, expected);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn task_gc_selects_by_ttl_then_session_cap_then_global_cap() {
        let home = std::env::temp_dir();
        let entry = |id: String, session: &str, ended_at: u64, status: TaskStatus| {
            let mut rec = sample_shell(&home, &id, 0, false);
            rec.session_id = session.into();
            rec.status = status;
            rec.ended_at = Some(ended_at);
            let output = Arc::new(Mutex::new(task::OutputState::new(None, 0)));
            TaskEntry::bare(rec, output)
        };
        let done = |id: String, session: &str, ended_at: u64| {
            entry(id, session, ended_at, TaskStatus::Completed)
        };
        let (ttl, now) = (1_000_000, 2_000_000);
        let per_session = crate::gc::MAX_FINISHED_TASKS_PER_SESSION;
        let mut tasks = Vec::new();
        // Five sessions of 450, finished one after another from s0 to s4.
        for s in 0..5u64 {
            for i in 0..450u64 {
                let at = 1_500_000 + s * 1_000 + i;
                tasks.push(done(format!("s{s}_{i:03}"), &format!("s{s}"), at));
            }
        }
        // The newest session, 20 over its own cap.
        for i in 0..per_session + 20 {
            tasks.push(done(format!("big_{i:03}"), "big", 1_900_000 + i as u64));
        }
        for i in 0..3 {
            tasks.push(done(format!("old_{i}"), "old", 10 + i));
        }
        tasks.push(entry("running".into(), "s0", 10, TaskStatus::Running));
        let mut lingering = done("lingering".into(), "s0", 10);
        lingering.group_lingering = true;
        tasks.push(lingering);

        // 2,750 survive the session cap; the global cap takes the oldest 750.
        let mut expected: Vec<String> = (0..3).map(|i| format!("old_{i}")).collect();
        expected.extend((0..20).map(|i| format!("big_{i:03}")));
        expected.extend((0..450).map(|i| format!("s0_{i:03}")));
        expected.extend((0..300).map(|i| format!("s1_{i:03}")));
        expected.sort();
        let mut selected: Vec<String> = expired_finished_tasks(tasks.iter(), now, ttl)
            .into_iter()
            .map(|t| t.task_id)
            .collect();
        selected.sort();
        assert_eq!(selected.len(), expected.len());
        assert_eq!(selected, expected);
    }

    #[tokio::test(start_paused = true)]
    async fn queued_shell_wait_keeps_its_budget_if_the_channel_closes() {
        let home = std::env::temp_dir();
        let state = Arc::new(Mutex::new(DaemonState::new(
            home.clone(),
            Registry::new(home.clone()),
            false,
        )));
        let (tx, _rx) = mpsc::channel(8);
        let writer = tokio::spawn(std::future::pending::<()>());
        install_test_session(&state, tx, writer.abort_handle());
        let id = "sh_qbudget";
        let replace_entry = |pid| {
            let record = sample_shell(&home, id, pid, pid == 0);
            let output = Arc::new(Mutex::new(task::OutputState::new(None, 0)));
            let entry = TaskEntry::bare(record, output);
            state
                .lock()
                .unwrap()
                .registry
                .tasks
                .insert(id.into(), entry);
        };
        replace_entry(0);
        let start = tokio::time::Instant::now();
        let (wait, ()) = tokio::join!(
            biased;
            handle_wait(&state, 1, id, 100),
            async {
                tokio::time::sleep(Duration::from_millis(60)).await;
                // Simulate losing the old sender while the task is still live.
                replace_entry(123);
            }
        );
        assert!(!wait.unwrap().done);
        assert_eq!(start.elapsed(), Duration::from_millis(100));
        writer.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn queued_shell_wait_returns_the_real_exit_after_admission() {
        let home = std::env::temp_dir().join(format!(
            "pi-famulus-qwait-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let state = Arc::new(Mutex::new(DaemonState::new(
            home.clone(),
            Registry::new(home.clone()),
            false,
        )));
        let (tx, _rx) = mpsc::channel(8);
        let writer = tokio::spawn(std::future::pending::<()>());
        install_test_session(&state, tx, writer.abort_handle());
        for code in [0, 7] {
            let id = format!("sh_qwait_{code}");
            let out_path = registry::task_output_path(&home, "sess", &id);
            std::fs::create_dir_all(out_path.parent().unwrap()).unwrap();
            let shell = QueuedShell {
                task_id: id.clone(),
                session_id: "sess".into(),
                conn_id: 1,
                kind: TaskKind::Shell,
                command: format!("printf hello; exit {code}"),
                cwd: home.to_string_lossy().into_owned(),
                env: HashMap::new(),
                timeout_ms: None,
                origin: None,
                key: None,
                label: None,
                shell: None,
                script_lease: None,
                out_path,
                queued_at_ms: now_ms(),
            };
            enqueue_shell(&state, shell).unwrap();

            // Poll wait first, then admit without yielding to the runner's exit watcher.
            let wait = handle_wait(&state, 1, &id, 10_000);
            tokio::pin!(wait);
            tokio::select! {
                biased;
                _ = &mut wait => panic!("queued task finished before admission"),
                _ = std::future::ready(()) => handle_admit_queued(&state, 1, &id).unwrap(),
            };
            let result = wait.await.unwrap();
            assert!(result.done);
            assert_eq!(result.exit_code, Some(code));
            assert_eq!(
                handle_output(&state, 1, &id, 0, 100).unwrap().chunk,
                "hello"
            );
        }
        writer.abort();
        let _ = std::fs::remove_dir_all(home);
    }

    #[tokio::test]
    async fn stopping_a_queued_shell_emits_task_exited() {
        let home = std::env::temp_dir().join(format!(
            "pi-famulus-qstop-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::create_dir_all(&home);
        let state = std::sync::Arc::new(Mutex::new(DaemonState::new(
            home.clone(),
            Registry::new(home.clone()),
            false,
        )));
        let (tx, mut rx) = mpsc::channel(8);
        let writer = tokio::spawn(std::future::pending::<()>());
        install_test_session(&state, tx, writer.abort_handle());
        let rec = sample_shell(&home, "sh_qstop", 0, true);
        {
            let mut st = state.lock().unwrap();
            let output = std::sync::Arc::new(Mutex::new(task::OutputState::new(None, 0)));
            st.registry
                .tasks
                .insert(rec.task_id.clone(), TaskEntry::bare(rec, output));
            st.load_queue.push_back(QueuedShell {
                task_id: "sh_qstop".into(),
                session_id: "sess".into(),
                conn_id: 1,
                kind: TaskKind::Shell,
                command: "sleep 30".into(),
                cwd: "/tmp".into(),
                env: HashMap::new(),
                timeout_ms: None,
                origin: None,
                key: None,
                label: None,
                shell: None,
                script_lease: None,
                out_path: home.join("out"),
                queued_at_ms: 1,
            });
        }
        handle_stop(&state, 1, "sh_qstop", Some("tui")).unwrap();
        let frame = rx.try_recv().expect("TaskExited frame");
        let v: serde_json::Value = serde_json::from_slice(&frame.bytes).unwrap();
        assert_eq!(v["event"], "task_exited", "{v}");
        assert_eq!(v["task_id"], "sh_qstop");
        assert_eq!(v["end_reason"], "stopped:tui");
        let e = &state.lock().unwrap().registry.tasks["sh_qstop"];
        assert_eq!(e.record.status, TaskStatus::Killed);
        assert!(!e.record.queued);
        writer.abort();
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn closing_a_session_finalizes_its_queued_shells() {
        let home = std::env::temp_dir().join(format!(
            "pi-famulus-qclose-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::create_dir_all(&home);
        let state = std::sync::Arc::new(Mutex::new(DaemonState::new(
            home.clone(),
            Registry::new(home.clone()),
            false,
        )));
        let rec = sample_shell(&home, "sh_qclose", 0, true);
        {
            let mut st = state.lock().unwrap();
            let output = std::sync::Arc::new(Mutex::new(task::OutputState::new(None, 0)));
            st.registry
                .tasks
                .insert(rec.task_id.clone(), TaskEntry::bare(rec, output));
            st.load_queue.push_back(QueuedShell {
                task_id: "sh_qclose".into(),
                session_id: "sess".into(),
                conn_id: 1,
                kind: TaskKind::Shell,
                command: "sleep 30".into(),
                cwd: "/tmp".into(),
                env: HashMap::new(),
                timeout_ms: None,
                origin: None,
                key: None,
                label: None,
                shell: None,
                script_lease: None,
                out_path: home.join("out"),
                queued_at_ms: 1,
            });
            finalize_queued_shells_for_session(&mut st, "sess", "session-closed");
        }
        {
            let st = state.lock().unwrap();
            let e = &st.registry.tasks["sh_qclose"];
            assert_eq!(e.record.status, TaskStatus::Killed);
            assert!(!e.record.queued);
            assert_eq!(e.record.end_reason.as_deref(), Some("session-closed"));
            assert!(st.load_queue.is_empty());
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn spawn_error_fails_a_queued_shell_instead_of_stranding_it() {
        let home = std::env::temp_dir().join(format!(
            "pi-famulus-qfail-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::create_dir_all(&home);
        let state = std::sync::Arc::new(Mutex::new(DaemonState::new(
            home.clone(),
            Registry::new(home.clone()),
            false,
        )));
        let rec = sample_shell(&home, "sh_qfail", 0, true);
        {
            let mut st = state.lock().unwrap();
            let output = std::sync::Arc::new(Mutex::new(task::OutputState::new(None, 0)));
            st.registry
                .tasks
                .insert(rec.task_id.clone(), TaskEntry::bare(rec, output));
        }
        fail_queued_shell(&state, "sh_qfail", "sess", "cannot spawn runner");
        let e = &state.lock().unwrap().registry.tasks["sh_qfail"];
        assert_eq!(e.record.status, TaskStatus::Failed);
        assert!(!e.record.queued);
        assert_eq!(e.record.end_reason.as_deref(), Some("spawn-failed"));
        let _ = std::fs::remove_dir_all(&home);
    }

    fn insert_record(state: &Shared, rec: TaskRecord) {
        let mut st = state.lock().unwrap();
        let output = std::sync::Arc::new(Mutex::new(task::OutputState::new(None, 0)));
        st.registry
            .tasks
            .insert(rec.task_id.clone(), TaskEntry::bare(rec, output));
    }

    #[tokio::test]
    async fn gone_or_sessionless_connection_fails_closed_instead_of_cli_access() {
        let home = std::env::temp_dir().join(format!(
            "pi-famulus-acc-closed-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::create_dir_all(&home);
        let state = std::sync::Arc::new(Mutex::new(DaemonState::new(
            home.clone(),
            Registry::new(home.clone()),
            false,
        )));
        let (tx, _rx) = mpsc::channel(8);
        let writer = tokio::spawn(std::future::pending::<()>());
        install_test_session(&state, tx.clone(), writer.abort_handle());

        let mut other = sample_shell(&home, "sh_other", 0, false);
        other.session_id = "sess-other".into();
        insert_record(&state, other);
        insert_record(&state, sample_shell(&home, "sh_mine", 0, false));

        let default_filter = || ListFilter {
            _all: true,
            session_id: None,
            paged: false,
            after: None,
            task_ids: None,
            exclude_child_bash: false,
            running_only: false,
            ended_since_ms: None,
            include_ids: Vec::new(),
        };

        // Live extension connection sees only its own session.
        let ok = handle_list(&state, 1, default_filter()).unwrap();
        assert_eq!(ok.tasks.len(), 1);
        assert_eq!(ok.tasks[0].task_id, "sh_mine");

        // Once removed (e.g. rebound while an async request is in flight),
        // `conn_id` must fail closed instead of degrading to `Access::Cli`.
        {
            let mut st = state.lock().unwrap();
            remove_conn(&mut st, 1, "rebound");
        }
        let err = handle_list(&state, 1, default_filter()).unwrap_err();
        assert_eq!(err.code, E_INTERNAL);
        assert_eq!(err.message, "connection gone");

        let out_err = handle_output(&state, 1, "sh_other", 0, 64).unwrap_err();
        assert_eq!(out_err.code, E_INTERNAL);

        // An extension connection without a session_id also fails closed.
        {
            let mut st = state.lock().unwrap();
            st.conns.insert(
                2,
                ConnHandle {
                    kind: crate::proto::ClientKind::Extension,
                    role: ConnRole::Parent,
                    child_id: None,
                    session_id: None,
                    tx,
                    die: std::sync::Arc::new(Notify::new()),
                    written: std::sync::Arc::new(Mutex::new(HashMap::new())),
                    writer: writer.abort_handle(),
                    supervisor: false,
                },
            );
        }
        let no_sess = handle_list(&state, 2, default_filter()).unwrap_err();
        assert_eq!(no_sess.code, E_SESSION_REQUIRED);

        writer.abort();
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn handle_list_server_filters_respect_session_scope_and_pinned_ids() {
        let home = std::env::temp_dir().join(format!(
            "pi-famulus-list-filter-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::create_dir_all(&home);
        let state = std::sync::Arc::new(Mutex::new(DaemonState::new(
            home.clone(),
            Registry::new(home.clone()),
            false,
        )));
        let (tx, _rx) = mpsc::channel(8);
        let writer = tokio::spawn(std::future::pending::<()>());
        install_test_session(&state, tx, writer.abort_handle());

        let mut run_parent = sample_shell(&home, "sh_run", 0, false);
        run_parent.started_at = 10;

        let mut run_child = sample_shell(&home, "sh_child_run", 0, false);
        run_child.started_at = 20;
        run_child.origin = Some(crate::proto::Origin {
            via: "child-bash".into(),
            child_id: Some("ch_1".into()),
            run_id: Some("run_1".into()),
        });

        let mut old_fg = sample_shell(&home, "sh_old_fg", 0, false);
        old_fg.started_at = 30;
        old_fg.status = TaskStatus::Completed;
        old_fg.ended_at = Some(1_000);

        let mut recent_fg = sample_shell(&home, "sh_recent_fg", 0, false);
        recent_fg.started_at = 40;
        recent_fg.status = TaskStatus::Completed;
        recent_fg.ended_at = Some(9_500);

        let mut tracked_old = sample_shell(&home, "sh_tracked_old", 0, false);
        tracked_old.started_at = 50;
        tracked_old.status = TaskStatus::Completed;
        tracked_old.ended_at = Some(500);

        let mut foreign = sample_shell(&home, "sh_foreign", 0, false);
        foreign.started_at = 60;
        foreign.session_id = "sess-other".into();

        for rec in [
            run_parent,
            run_child,
            old_fg,
            recent_fg,
            tracked_old,
            foreign,
        ] {
            insert_record(&state, rec);
        }

        let ids_of =
            |res: ListOk| -> Vec<String> { res.tasks.into_iter().map(|t| t.task_id).collect() };

        // Reconcile-style filter: exclude child-bash, keep ended >= 9_000 plus
        // pinned tracked ids, and never cross session boundaries.
        let reconciled = handle_list(
            &state,
            1,
            ListFilter {
                _all: true,
                session_id: None,
                paged: true,
                after: None,
                task_ids: None,
                exclude_child_bash: true,
                running_only: false,
                ended_since_ms: Some(9_000),
                include_ids: vec!["sh_tracked_old".into(), "sh_foreign".into()],
            },
        )
        .unwrap();
        assert_eq!(
            ids_of(reconciled),
            vec!["sh_run", "sh_recent_fg", "sh_tracked_old"]
        );

        // Reload-reconcile / task_list(all=false) style: running_only + pinned ids.
        let running = handle_list(
            &state,
            1,
            ListFilter {
                _all: false,
                session_id: None,
                paged: true,
                after: None,
                task_ids: None,
                exclude_child_bash: true,
                running_only: true,
                ended_since_ms: None,
                include_ids: vec!["sh_tracked_old".into()],
            },
        )
        .unwrap();
        assert_eq!(ids_of(running), vec!["sh_run", "sh_tracked_old"]);

        // Exact task_ids lookup stays scoped to the caller's session.
        let lookup = handle_list(
            &state,
            1,
            ListFilter {
                _all: true,
                session_id: None,
                paged: true,
                after: None,
                task_ids: Some(vec!["sh_old_fg".into(), "sh_foreign".into()]),
                exclude_child_bash: false,
                running_only: false,
                ended_since_ms: None,
                include_ids: Vec::new(),
            },
        )
        .unwrap();
        assert_eq!(ids_of(lookup), vec!["sh_old_fg"]);

        writer.abort();
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn revoke_script_lease_cancels_queued_and_rejects_late_start() {
        let home = std::env::temp_dir().join(format!(
            "pi-famulus-lease-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::create_dir_all(&home);
        let state = std::sync::Arc::new(Mutex::new(DaemonState::new(
            home.clone(),
            Registry::new(home.clone()),
            false,
        )));
        let (tx, mut _rx) = mpsc::channel(8);
        let writer = tokio::spawn(std::future::pending::<()>());
        install_test_session(&state, tx, writer.abort_handle());
        let mut rec = sample_shell(&home, "sh_lease_q", 0, true);
        rec.script_lease = Some("lease-1".into());
        rec.started_at = now_ms().saturating_sub(250);
        {
            let mut st = state.lock().unwrap();
            let output = std::sync::Arc::new(Mutex::new(task::OutputState::new(None, 0)));
            st.registry
                .tasks
                .insert(rec.task_id.clone(), TaskEntry::bare(rec, output));
            st.load_queue.push_back(QueuedShell {
                task_id: "sh_lease_q".into(),
                session_id: "sess".into(),
                conn_id: 1,
                kind: TaskKind::Shell,
                command: "sleep 30".into(),
                cwd: "/tmp".into(),
                env: HashMap::new(),
                timeout_ms: None,
                origin: Some(Origin {
                    via: "bash-fg".into(),
                    child_id: None,
                    run_id: None,
                }),
                key: None,
                label: None,
                shell: None,
                script_lease: Some("lease-1".into()),
                out_path: home.join("out"),
                queued_at_ms: 1,
            });
        }

        // Wait timeout while queued must report queued: true and queue_ms.
        let waited = handle_wait(&state, 1, "sh_lease_q", 10).await.unwrap();
        assert!(!waited.done);
        assert!(waited.queued);
        assert!(waited.queue_ms.unwrap_or(0) >= 200);

        // Revoking the lease atomically cancels queued tasks.
        let revoked = handle_revoke_script_lease(&state, 1, "lease-1").unwrap();
        assert_eq!(revoked.cancelled_queued, 1);
        assert_eq!(revoked.stopped_running, 0);
        {
            let st = state.lock().unwrap();
            let e = &st.registry.tasks["sh_lease_q"];
            assert_eq!(e.record.status, TaskStatus::Killed);
            assert!(!e.record.queued);
            assert_eq!(e.record.end_reason.as_deref(), Some("stopped:script-lease"));
            assert!(st.load_queue.is_empty());
        }

        // A late start using the revoked lease is rejected before queueing/spawning.
        let late = handle_start(
            &state,
            1,
            StartSpec {
                kind: TaskKind::Shell,
                command: "echo should-not-run".into(),
                cwd: Some(home.to_string_lossy().into_owned()),
                env: HashMap::new(),
                timeout_ms: None,
                origin: None,
                key: None,
                label: None,
                shell: None,
                script_lease: Some("lease-1".into()),
            },
        );
        assert!(late.is_err());
        assert!(late.unwrap_err().message.contains("revoked"));
        writer.abort();
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn start_rejects_empty_shell_path() {
        let home = std::env::temp_dir().join(format!(
            "pi-famulus-badshell-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::create_dir_all(&home);
        let state = std::sync::Arc::new(Mutex::new(DaemonState::new(
            home.clone(),
            Registry::new(home.clone()),
            false,
        )));
        let (tx, _rx) = mpsc::channel(8);
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let writer = tokio::spawn(std::future::pending::<()>());
            install_test_session(&state, tx, writer.abort_handle());
            let res = handle_start(
                &state,
                1,
                StartSpec {
                    kind: TaskKind::Shell,
                    command: "echo hi".into(),
                    cwd: None,
                    env: HashMap::new(),
                    timeout_ms: None,
                    origin: None,
                    key: None,
                    label: None,
                    shell: Some(ShellSpec {
                        path: "   ".into(),
                        args: vec!["-c".into()],
                        command_transport: None,
                    }),
                    script_lease: None,
                },
            );
            assert!(res.is_err());
            assert!(res.unwrap_err().message.contains("empty shell path"));
            writer.abort();
        });
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn wait_at_timeout_deadline_returns_done_true() {
        let home = std::env::temp_dir().join(format!(
            "pi-famulus-wd1-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::create_dir_all(&home);
        let state = std::sync::Arc::new(Mutex::new(DaemonState::new(
            home.clone(),
            Registry::new(home.clone()),
            false,
        )));
        let (tx, _rx) = mpsc::channel(8);
        let writer = tokio::spawn(std::future::pending::<()>());
        install_test_session(&state, tx, writer.abort_handle());

        let started = handle_start(
            &state,
            1,
            StartSpec {
                kind: TaskKind::Shell,
                command: "sleep 10".into(),
                cwd: Some(home.to_string_lossy().into_owned()),
                env: HashMap::new(),
                timeout_ms: Some(150),
                origin: None,
                key: None,
                label: None,
                shell: None,
                script_lease: None,
            },
        )
        .unwrap();

        let waited = handle_wait(&state, 1, &started.task_id, 150).await.unwrap();
        assert!(
            waited.done,
            "wait matching timeout_ms must return done:true instead of false background handoff"
        );
        writer.abort();
        let _ = std::fs::remove_dir_all(&home);
    }
}
