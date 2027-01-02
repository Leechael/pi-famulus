//! Daemon core (design doc §3.1–§3.4): unix socket listener, accept loop,
//! hello handshake + connection registry, request dispatch, event fanout, and
//! the anti-zombie lifecycle — zero active connections for 5s -> graceful
//! shutdown (SIGTERM all task groups -> 2s -> SIGKILL -> clean socket/pid).

use crate::hosted::Conversation;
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
    /// `DaemonState::activity_seq` at its latest connect or disconnect.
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
    pub next_conn_id: u64,
    pub idle_timer: Option<tokio::task::JoinHandle<()>>,
    pub shutdown: bool,
    pub shutdown_notify: Arc<Notify>,
    /// Counts session connects and disconnects: a session sweep spares a
    /// session active since its scan began.
    activity_seq: u64,
    /// The latest `activity` of the sessions pruned from memory.
    evicted_activity: u64,
    /// Test hooks of the session sweep: the size of each batch committed, and
    /// a call around each rename into the trash.
    #[cfg(test)]
    gc_batches: Vec<usize>,
    #[cfg(test)]
    gc_hook: Option<fn(retention::GcPoint, &Path)>,
    /// Set once the sweeps are scheduled.
    sweeper: Option<Arc<retention::Sweeper>>,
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
    /// Which such grace is under way: a later one outlasts the timer of an
    /// earlier one.
    hold_epoch: u64,
    /// Held shared for each removal or move (`retention::removals_allowed`);
    /// an upgrade takes it exclusively to wait for those under way.
    pub(crate) gate: Arc<tokio::sync::RwLock<()>>,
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
    /// The accept loop has taken a ready upgrade: until it is over, no idle
    /// shutdown.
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

mod retention;

use retention::{run_record_gc, spawn_sweeps, sweep_before_idle_exit};

/// Bound on remembered start keys.
const START_KEYS_MAX: usize = 512;

/// Bytes the `status` session list may take of the 4 MiB frame.
const STATUS_SESSIONS_BUDGET: usize = 2 * 1024 * 1024;

/// How deep the `record` or `request` of an event may be for its frame to go
/// as it is, and how deep a trimmed one is left.
const PAYLOAD_MAX_DEPTH: usize = 64;
/// The same for the `usage` a trimmed record keeps.
const USAGE_MAX_DEPTH: usize = 8;
/// Longest identifier or path a cut event carries.
const EVENT_ID_MAX_BYTES: usize = 4 << 10;

/// Disconnected sessions without work kept in memory.
const DISCONNECTED_SESSIONS_MEM_MAX: usize = 512;
/// Bound on remembered revoked script leases.
const REVOKED_LEASES_MAX: usize = 2048;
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
            next_conn_id: 1,
            idle_timer: None,
            activity_seq: 0,
            evicted_activity: 0,
            sweeper: None,
            #[cfg(test)]
            gc_batches: Vec::new(),
            #[cfg(test)]
            gc_hook: None,
            shutdown: false,
            shutdown_notify: Arc::new(Notify::new()),
            clock: crate::clock::Clock::from_env(),
            park_tx: tokio::sync::watch::channel(false).0,
            upgrading: false,
            hold_idle: false,
            hold_epoch: 0,
            gate: Default::default(),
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
    for s in &snap.sessions {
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
    for (sid, key) in snap.start_keys.iter().cloned() {
        st.start_keys.push_back((sid, key));
    }
    let _ = snap.agent_permits;
    let _ = snap.agent_permit_details;
    let _ = snap.agent_permit_flags;
    let clock = st.clock.clone();
    clock.resume_at(snap.clock_now_ms);
    let state: Shared = Arc::new(Mutex::new(st));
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

/// An upgrade has closed every connection, whether or not it got to exec. For
/// [`HANDOVER_GRACE`], while clients reconnect, there is no idle exit and
/// nothing is removed or moved.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn hold_for_reconnect(state: &Shared) {
    let (clock, epoch) = {
        let mut st = state.lock().unwrap();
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

/// Resolves when `signal` arrives; never, without a listener.
#[cfg(unix)]
async fn received(signal: &mut Option<tokio::signal::unix::Signal>) {
    match signal {
        Some(signal) => {
            signal.recv().await;
        }
        None => std::future::pending().await,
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
    spawn_sweeps(&state);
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
                    // Claimed before the first await.
                    if let Some(ready) = crate::handover::claim(&state) {
                        if let Some(runtime) = intercom.take() {
                            crate::intercom::carry_dedup(runtime.shutdown_for_handover().await);
                        }
                        // Returns only if the upgrade did not happen.
                        let performing = crate::handover::perform(&state, listener.as_raw_fd(), daemon_lock.raw_fd(), ready);
                        let signalled = async {
                            tokio::select! {
                                () = received(&mut sigterm) => {}
                                () = received(&mut sigint) => {}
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
    !matches!(s, "" | "." | "..")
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
                let mut m = written.lock().unwrap();
                let e = m.entry(task).or_insert(0);
                *e = (*e).max(cursor);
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

    let notice_role = info.role;
    let notice_file = info.session_file.clone();
    // Before this connection claims the child its file may be.
    let hosted_notice = (notice_role != ConnRole::Child)
        .then(|| {
            let st = state.lock().unwrap();
            st.hosted
                .lookup(session_id.as_deref(), notice_file.as_deref())
        })
        .flatten();
    let conn_id = match register_conn(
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
        Ok(id) => id,
        Err(e) => {
            let _ = tx.send(encode_error(&hello.id, &e.code, &e.message)).await;
            return;
        }
    };
    let started_at = state.lock().unwrap().started_at_ms;
    let _ = tx
        .send(encode_ok(
            &hello.id,
            &HelloOk {
                version: crate::VERSION.to_string(),
                pid: std::process::id(),
                started_at,
                protocol: PROTOCOL,
                hosted: hosted_notice,
            },
        ))
        .await;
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
) -> Result<u64, ProtoError> {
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
    // Before a rebind lets go of the one it replaces, so that a child the
    // session's pi has is never its parent's in between.
    if let Some(file) = info.session_file.as_deref() {
        let sid = session_id.as_deref().unwrap_or("");
        st.hosted
            .open_session(conn_id, sid, file, info.role == ConnRole::Child);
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
    Ok(conn_id)
}

fn remove_conn(st: &mut DaemonState, conn_id: u64, why: &str) {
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
                    s.conn_id = None; // session now disconnected (§3.2)
                    s.last_seen = now_ms();
                    st.activity_seq += 1;
                    s.activity = st.activity_seq;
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
        // Not for a rebind, which registers the session again, nor for an
        // upgrade, which closes everyone and hands the sessions over.
        if why == "closed" {
            prune_sessions(st);
        }
        st.load_notify.notify_one();
    }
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
        remove_conn(&mut st, id, why);
    }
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

fn release_settled_sibling_permit(st: &mut DaemonState, notice: &crate::hosted::Notice) {
    let _ = (st, notice);
}
fn start_agent_loops(state: &Shared) {
    let rx = state.lock().unwrap().agent_notices.take();
    if let Some(mut rx) = rx {
        let state = state.clone();
        tokio::spawn(async move {
            while let Some(notice) = rx.recv().await {
                // News of a process that has been replaced is not passed on.
                let replaced = {
                    let mut st = state.lock().unwrap();
                    release_settled_sibling_permit(&mut st, &notice);
                    st.hosted.replaced_since(&notice)
                };
                if replaced.is_none() {
                    let st = state.lock().unwrap();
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
                            let _ = conn.tx.try_send(encode_event(&notice.event));
                        }
                    }
                }
                // The caps hold as soon as a child is parked or exits.
                if matches!(
                    &notice.event,
                    EventKind::AgentState { residency, .. } if residency != "warm"
                ) {
                    run_record_gc(&state, None);
                }
                if matches!(
                    &notice.event,
                    EventKind::AgentState { activity, .. } if activity == "failed"
                ) {
                    stop_child_bash_of(&state, &notice.child_id, replaced);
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
            // A child stops being alive without any connection closing.
            maybe_arm_idle_timer(&state);
            crate::lifecycle::rotate_home_logs(&home);
        }
    });
}

/// Whether something keeps the daemon from shutting down for idleness.
fn idle_exit_blocked(st: &DaemonState) -> bool {
    st.shutdown
        || st.upgrade_claimed
        || st.upgrading
        || st.hold_idle
        || st.conns.values().any(|c| c.role != ConnRole::Child)
        || st.hosted.live_count() > 0
}

/// §3.2: arm the 5s idle timer when the last parent/cli connection went away
/// and no hosted subagent is still warm.
///
/// The timer decides only while it is still the one in `idle_timer`: a hello
/// takes it out. Whatever it decides, it leaves the slot empty, so a later
/// idle period can arm again.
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
            if let Err(error) = handle_watch_on(&state, conn_id, &task_id, &id) {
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
            let status = handle_status(
                &state,
                include_sessions.unwrap_or(true),
                include_disconnected.unwrap_or(true),
            );
            respond(&tx, &id, status).await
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
        } => {
            let asked = parent_session(&state, conn_id)
                .and_then(|parent| Ok((parent, Conversation::parse(conversation.as_deref())?)));
            match asked {
                Ok((parent, conversation)) => {
                    let hosted = {
                        let st = state.lock().unwrap();
                        st.hosted.clone()
                    };
                    let spawned = hosted.spawn(
                        &parent,
                        &child_id,
                        &run_id,
                        &name,
                        argv,
                        cwd,
                        env,
                        session_file,
                        conversation,
                    );
                    respond(&tx, &id, spawned.await).await
                }
                Err(e) => respond(&tx, &id, Err::<serde_json::Value, _>(e)).await,
            }
        }
        RequestKind::AgentInput {
            child_id,
            op,
            text,
            source,
            since,
            conversation,
        } => match authorize_agent(&state, conn_id, &child_id, true)
            .and_then(|()| Conversation::parse(conversation.as_deref()))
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
            let sent = if hosted.is_retired_conn(&child_id, conn_id) {
                Err(replaced_process())
            } else {
                hosted
                    .comms(&child_id, &request_id, &reason, &message)
                    .await
            };
            match sent {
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
            let result = {
                let st = state.lock().unwrap();
                let child_id = st
                    .conns
                    .get(&conn_id)
                    .and_then(|c| c.child_id.clone())
                    .unwrap_or_default();
                if st.hosted.is_retired_conn(&child_id, conn_id) {
                    Err(replaced_process())
                } else {
                    st.hosted.cache(&child_id, expires_at, tier, lifetime_ms);
                    Ok(UnitOk {})
                }
            };
            respond(&tx, &id, result).await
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
        RequestKind::MeshPeer { action, fingerprint, address } => {
            respond(&tx, &id, handle_mesh_peer(&state, action, fingerprint, address).await).await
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
    let frame = match result {
        Ok(body) => encode_ok(id, &body),
        Err(e) => encode_error(id, &e.code, &e.message),
    };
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

/// Every success reply is built here: one that does not fit a frame becomes
/// an error, so the request is still answered.
fn encode_ok<T: Serialize>(id: &str, body: &T) -> OutFrame {
    let bytes = encode(&Response {
        v: PROTO_VERSION,
        id: id.to_string(),
        ok: true,
        body,
    });
    if bytes.len() > MAX_FRAME_SIZE as usize {
        return oversized_reply(id);
    }
    OutFrame::plain(Arc::new(bytes))
}

/// Every error reply is built here. A message can quote the request, so this
/// one too can be too large for a frame.
fn encode_error(id: &str, code: &str, message: &str) -> OutFrame {
    let bytes = error_bytes(id, code, message);
    if bytes.len() > MAX_FRAME_SIZE as usize {
        return oversized_reply(id);
    }
    OutFrame::plain(Arc::new(bytes))
}

/// What replaces a reply that does not fit. Only the id is the request's: one
/// near the frame size leaves no room for any answer, and the writer drops it.
fn oversized_reply(id: &str) -> OutFrame {
    let message = "response exceeds the 4 MiB frame limit";
    OutFrame::plain(Arc::new(error_bytes(id, E_INTERNAL, message)))
}

fn error_bytes(id: &str, code: &str, message: &str) -> Vec<u8> {
    encode(&Response {
        v: PROTO_VERSION,
        id: id.to_string(),
        ok: false,
        body: ErrorBody {
            error: ProtoError::new(code, message),
        },
    })
}

fn encode_event(kind: &EventKind) -> OutFrame {
    OutFrame::plain(encode_event_bytes(kind))
}

/// Every event frame is built here, so that its readers can take it: within
/// `MAX_FRAME_SIZE`, and its payload within [`PAYLOAD_MAX_DEPTH`], since a
/// frame parses only 127 levels deep and its envelope is one of them. What is
/// not is cut down instead of being dropped by the writer or refused by the
/// reader. An intercom frame is left whole: [`relay_push`] tells its sender
/// that it did not fit.
// deferred: refusing ids over `EVENT_ID_MAX_BYTES` where they come in; only an event too large for a frame has them cut | impact: a decision request with such a `request_id` is named by a cut one, so the reply finds nothing and the child waits out the 10 minutes | trigger: a client that makes ids that long
fn encode_event_bytes(event: &EventKind) -> Arc<Vec<u8>> {
    let bytes = event_bytes(event);
    let original = bytes.len();
    let fits = original <= MAX_FRAME_SIZE as usize;
    let cut_id = |id: &str| truncate_utf8_bytes(id, EVENT_ID_MAX_BYTES);
    Arc::new(match event {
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
            event_bytes(&EventKind::AgentUi {
                child_id: cut_id(child_id),
                request: named,
            })
        }
        EventKind::Intercom { .. } => bytes,
        _ if fits => bytes,
        // The client frames the records' lines from the chunk again.
        EventKind::Output {
            task_id,
            chunk,
            next_cursor,
            monitor_records: Some(records),
            ..
        } => {
            return encode_event_bytes(&EventKind::Output {
                task_id: task_id.clone(),
                chunk: chunk.clone(),
                next_cursor: *next_cursor,
                monitor_records: None,
                monitor_records_dropped: Some(records.len() as u64),
            })
        }
        // What is left holds only strings.
        _ => {
            let mut value = serde_json::json!(event);
            cut_event_strings(&mut value, "");
            serde_json::from_value::<EventKind>(value).map_or(bytes, |cut| event_bytes(&cut))
        }
    })
}

/// An event's frame as it is, whatever its size.
fn event_bytes(kind: &EventKind) -> Vec<u8> {
    encode(&Event::new(kind.clone()))
}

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
        Value::String(s) => Value::String(truncate_utf8_bytes(s, text)),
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
fn encode_trimmed_rpc(child_id: &str, record: &serde_json::Value, original: usize) -> Vec<u8> {
    let encode = |mut record: serde_json::Value| {
        if let Some(fields) = record.as_object_mut() {
            fields.insert("payload_truncated".into(), true.into());
            fields.insert("original_bytes".into(), original.into());
        }
        event_bytes(&EventKind::AgentRpc {
            child_id: child_id.to_string(),
            record,
        })
    };
    let fits = |frame: &Vec<u8>| frame.len() <= MAX_FRAME_SIZE as usize;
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
fn cut_event_strings(value: &mut serde_json::Value, key: &str) {
    use serde_json::Value;
    match value {
        Value::String(s) => {
            let max = match key {
                "command" | "chunk" | "message" | "last_text" => MAX_LAST_TEXT_BYTES,
                _ => EVENT_ID_MAX_BYTES,
            };
            *s = truncate_utf8_bytes(s, max);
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
        let _ = tx.try_send(encode_event(&kind));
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
        st.home.clone()
    };
    let (out_file, _) = task::open_output_files(&q.out_path)
        .map_err(|e| ProtoError::new(E_INTERNAL, format!("open output: {e}")))?;
    let output = Arc::new(Mutex::new(task::OutputState::new(Some(out_file), 0)));
    let record = TaskRecord {
        task_id: q.task_id.clone(),
        session_id: q.session_id.clone(),
        kind: q.kind,
        command: truncate_utf8_bytes(&q.command, MAX_RECORD_COMMAND_BYTES),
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
        // Stopped after it was taken from the queue.
        if cancelled(&st, &q.task_id) {
            return Ok(not_started(q.task_id));
        }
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
    let record = TaskRecord {
        task_id: q.task_id.clone(),
        session_id: q.session_id.clone(),
        kind: q.kind,
        command: truncate_utf8_bytes(&q.command, MAX_RECORD_COMMAND_BYTES),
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
        if cancelled(&st, &q.task_id) {
            // Stopped while it was being spawned. The record just written
            // says it runs: put the stop back.
            let _ = task::signal_group(pid, task::SIGKILL);
            #[cfg(windows)]
            crate::sys::drop_job(pid, parts.job_generation);
            if let Some(e) = st.registry.tasks.get(&q.task_id) {
                let _ = registry::persist_record(&home, &e.record);
            }
            return Ok(not_started(q.task_id));
        }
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
            command: truncate_utf8_bytes(&q.command, MAX_RECORD_COMMAND_BYTES),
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

/// Whether `task_id` was queued and has been ended since: only a task that
/// waited has an entry before it is spawned.
fn cancelled(st: &DaemonState, task_id: &str) -> bool {
    st.registry
        .tasks
        .get(task_id)
        .is_some_and(|e| !e.record.queued)
}

fn not_started(task_id: String) -> StartOk {
    StartOk {
        task_id,
        pid: 0,
        queued: false,
        nice: 0,
    }
}

fn drain_load_queue(state: &Shared) {
    maybe_auto_renice(state);
    loop {
        let next = {
            let mut st = state.lock().unwrap();
            // Nothing starts once a shutdown is decided: it ends the queue.
            if st.load_queue.is_empty() || st.shutdown {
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
                if !cancelled(&st, &q.task_id) {
                    st.load_queue.push_front(q);
                }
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

/// Ends a shell that waits for load: it has no process to signal, leaves the
/// queue, is never started, and its waiters wake. `false` when `task_id` is
/// not such a shell. [`tell_cancelled`] tells the session of it, once the
/// state lock is let go.
fn cancel_queued(st: &mut DaemonState, task_id: &str, end_reason: &str) -> bool {
    let Some(e) = st.registry.tasks.get_mut(task_id) else {
        return false;
    };
    if !e.record.queued {
        return false;
    }
    e.request_kill(end_reason);
    e.record.queued = false;
    e.record.status = TaskStatus::Killed;
    e.record.ended_at = Some(now_ms());
    e.record.end_reason = Some(end_reason.into());
    let _ = e.status_tx.send(TaskStatus::Killed);
    let _ = registry::persist_record(&st.home, &e.record);
    st.load_queue.retain(|q| q.task_id != task_id);
    true
}

fn tell_cancelled(state: &Shared, sid: &str, task_id: &str) {
    let Some(event) = queued_exit_event(state, task_id) else {
        return;
    };
    let home = state.lock().unwrap().home.clone();
    crate::events::emit(
        &home,
        Some(sid),
        "task.exit",
        Some(task_id),
        serde_json::json!({"status": "killed", "end_reason": event_end_reason(&event)}),
    );
    send_event_to_session(state, sid, event);
}

/// The queued tasks of a session, or of those `of` picks: from the registry,
/// which has one the queue has handed to a spawn.
fn queued_tasks(st: &DaemonState, of: impl Fn(&TaskRecord) -> bool) -> Vec<(String, String)> {
    st.registry
        .tasks
        .values()
        .filter(|e| e.record.queued && of(&e.record))
        .map(|e| (e.record.task_id.clone(), e.record.session_id.clone()))
        .collect()
}

fn finalize_queued_shells_for_session(st: &mut DaemonState, sid: &str, end_reason: &str) {
    let queued_ids: Vec<String> = queued_tasks(st, |r| r.session_id == sid)
        .into_iter()
        .map(|(task_id, _)| task_id)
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
        // Stopped meanwhile: that stands.
        if !e.record.queued {
            return;
        }
        e.record.queued = false;
        e.record.status = TaskStatus::Failed;
        e.record.ended_at = Some(now);
        e.record.end_reason = Some("spawn-failed".into());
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
            if !queued {
                e.request_kill(&end_reason_for_stop(reason));
            }
            (e.record.pid, e.record.session_id.clone(), queued)
        };
        if queued {
            cancel_queued(&mut st, task_id, &end_reason_for_stop(reason));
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
        // No process yet: nothing to signal.
        tell_cancelled(state, &sid, task_id);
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

        let queued_ids: Vec<String> = queued_tasks(&st, |r| {
            r.session_id == sid && r.script_lease.as_deref() == Some(lease_id)
        })
        .into_iter()
        .map(|(task_id, _)| task_id)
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
/// With `before`, only the shells started before then: those of a process of
/// the child that has since been replaced.
pub(crate) fn stop_child_bash_of(state: &Shared, child_id: &str, before: Option<u64>) {
    let victims: Vec<(String, u32, String, bool)> = {
        let mut st = state.lock().unwrap();
        let mut victims = Vec::new();
        for e in st.registry.tasks.values_mut() {
            let ours = e.record.origin.as_ref().is_some_and(|origin| {
                origin.via == "child-bash" && origin.child_id.as_deref() == Some(child_id)
            });
            let replacements = before.is_some_and(|at| e.record.started_at >= at);
            if !ours || replacements || !e.owns_live_group() {
                continue;
            }
            if e.record.status == TaskStatus::Running {
                e.request_kill("stopped:tool");
            }
            victims.push((
                e.record.task_id.clone(),
                e.record.pid,
                e.record.session_id.clone(),
                e.record.queued,
            ));
        }
        for (task_id, _, _, queued) in &victims {
            if *queued {
                cancel_queued(&mut st, task_id, "stopped:tool");
            }
        }
        victims
    };
    for (task_id, pid, sid, queued) in victims {
        let home = state.lock().unwrap().home.clone();
        crate::events::emit(
            &home,
            Some(&sid),
            "task.stop",
            Some(&task_id),
            serde_json::json!({ "reason": "tool", "child_id": child_id }),
        );
        if queued {
            tell_cancelled(state, &sid, &task_id);
            continue;
        }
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

fn replaced_process() -> ProtoError {
    ProtoError::new(E_FORBIDDEN, "this process of the child has been replaced")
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
    let mut size = 0usize;
    let mut take = 0usize;
    for r in &tasks {
        let n = serde_json::to_vec(r).map(|v| v.len() + 1).unwrap_or(0);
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
fn handle_watch_on(
    state: &Shared,
    conn_id: u64,
    task_id: &str,
    req_id: &str,
) -> Result<(), ProtoError> {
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
    // waiting on this same lock.
    let _ = tx.try_send(encode_ok(req_id, &UnitOk {}));
    let monitor = st
        .registry
        .tasks
        .get(task_id)
        .and_then(|e| e.monitor.as_ref());
    queue_output_replay(&tx, task_id, &path, from, to, monitor);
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
                let queued = e.record.queued;
                v.push((e.record.task_id.clone(), e.record.pid, running, queued));
            }
        }
        for (task_id, _, _, queued) in &v {
            if *queued {
                cancel_queued(&mut st, task_id, end_reason::SESSION_END);
            }
        }
        if let Some(session) = st.sessions.get_mut(&sid) {
            session.ended_clean = true;
        }
        (v, st.home.clone(), sid)
    };
    for (tid, pid, running, queued) in &victims {
        if *running {
            crate::events::emit(
                &home,
                Some(&sid),
                "task.stop",
                Some(tid),
                serde_json::json!({ "reason": "session-end" }),
            );
        }
        if *queued {
            tell_cancelled(state, &sid, tid);
            continue;
        }
        let _ = task::signal_group(*pid, task::SIGTERM);
        spawn_kill_reaper(state, tid, *pid);
    }
    Ok(ShutdownSessionOk {
        stopped: victims
            .into_iter()
            .filter(|(_, _, running, _)| *running)
            .map(|(t, ..)| t)
            .collect(),
    })
}

/// Sessions that still own something running: a task, a process group left
/// behind by one, or a hosted child.
fn sessions_with_work(st: &DaemonState) -> HashSet<String> {
    let mut working = st.hosted.live_parents();
    working.extend(
        st.registry
            .tasks
            .values()
            .filter(|e| e.record.status == TaskStatus::Running || e.owns_live_group())
            .map(|e| e.record.session_id.clone()),
    );
    working
}

/// Keep at most [`DISCONNECTED_SESSIONS_MEM_MAX`] disconnected sessions
/// without work, dropping the longest unseen. Only memory: their files stay,
/// and a session that reconnects is registered again.
fn prune_sessions(st: &mut DaemonState) {
    let disconnected = st.sessions.values().filter(|s| s.conn_id.is_none()).count();
    if disconnected <= DISCONNECTED_SESSIONS_MEM_MAX {
        return;
    }
    let working = sessions_with_work(st);
    let mut idle: Vec<(u64, String)> = st
        .sessions
        .iter()
        .filter(|(sid, s)| s.conn_id.is_none() && !working.contains(*sid))
        .map(|(sid, s)| (s.last_seen, sid.clone()))
        .collect();
    let excess = idle.len().saturating_sub(DISCONNECTED_SESSIONS_MEM_MAX);
    idle.sort_unstable();
    for (_, sid) in idle.into_iter().take(excess) {
        if let Some(gone) = st.sessions.remove(&sid) {
            st.evicted_activity = st.evicted_activity.max(gone.activity);
        }
    }
}

/// The `status` session list, within [`STATUS_SESSIONS_BUDGET`]: connected
/// sessions, then those with work, then the others, the latest seen first.
/// The flag says whether the budget cut it.
fn list_sessions(st: &DaemonState, include_disconnected: bool) -> (Vec<SessionInfo>, bool) {
    let working = sessions_with_work(st);
    let mut ordered: Vec<(u8, &String, &SessionEntry)> = st
        .sessions
        .iter()
        .filter_map(|(sid, s)| {
            let rank = match (s.conn_id, working.contains(sid)) {
                (Some(_), _) => 0,
                (None, true) => 1,
                (None, false) if include_disconnected => 2,
                (None, false) => return None,
            };
            Some((rank, sid, s))
        })
        .collect();
    ordered.sort_by_key(|(rank, sid, s)| (*rank, std::cmp::Reverse(s.last_seen), *sid));
    let now = now_ms();
    let mut listed = Vec::new();
    let mut size = 0;
    for (_, sid, s) in ordered {
        let info = SessionInfo {
            session_id: sid.clone(),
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
        size += serde_json::to_vec(&info).map_or(0, |v| v.len() + 1);
        if size > STATUS_SESSIONS_BUDGET {
            return (listed, true);
        }
        listed.push(info);
    }
    (listed, false)
}

fn handle_status(
    state: &Shared,
    include_sessions: bool,
    include_disconnected: bool,
) -> Result<StatusOk, ProtoError> {
    let messaging = messaging_status(state);
    let st = state.lock().unwrap();
    // Status is read-only. Extensions need it so task_list can drop ghost
    // agents whose session is no longer connected. Shutdown stays cli-only.
    let (sessions, sessions_truncated) = if include_sessions {
        list_sessions(&st, include_disconnected)
    } else {
        (Vec::new(), false)
    };
    let connected = st.sessions.values().filter(|s| s.conn_id.is_some()).count();
    let session_counts = SessionCounts {
        connected,
        disconnected: st.sessions.len() - connected,
        total: st.sessions.len(),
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
        warm_agents: Some(st.hosted.live_ids()),
        version: crate::VERSION.to_string(),
        pid: std::process::id(),
        uptime_ms: now_ms().saturating_sub(st.started_at_ms),
        sessions,
        session_counts: Some(session_counts),
        sessions_truncated,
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
    dialling_bridge(state)?.mesh_reconnect_now();
    Ok(UnitOk {})
}

async fn handle_mesh_peer(
    state: &Shared,
    action: MeshPeerAction,
    fingerprint: String,
    address: String,
) -> Result<UnitOk, ProtoError> {
    let rt = dialling_bridge(state)?;
    rt.mesh_peer(action, fingerprint, address).await.map_err(|error| ProtoError::new(E_INTERNAL, error))?;
    Ok(UnitOk {})
}

/// The bridge that dials the mesh peers and the relay, or why there is none.
fn dialling_bridge(state: &Shared) -> Result<Arc<crate::intercom::Runtime>, ProtoError> {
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
            Ok(rt)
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
                let protocol = state.lock().unwrap().sessions.get(&session_id).and_then(|entry| entry.protocol);
                let created = crate::intercom::port::Port::new(
                    rt.clone(),
                    crate::intercom::port::PortOrigin::Manager {
                        session_id: session_id.clone(),
                        pi_pid,
                        protocol,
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
        let frame = match &result {
            Ok(value) => encode_ok(&op.id, value),
            Err(error) => encode_error(&op.id, E_BAD_REQUEST, error),
        };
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

    // Queued shells first: they have no process.
    let queued = {
        let mut st = state.lock().unwrap();
        let queued = queued_tasks(&st, |_| true);
        for (task_id, _) in &queued {
            cancel_queued(&mut st, task_id, end_reason::MANAGER_SHUTDOWN);
        }
        queued
    };
    for (task_id, sid) in &queued {
        tell_cancelled(state, sid, task_id);
    }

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
    let running = running + queued.len();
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
        assert!(!valid_session_id("."));
        assert!(!valid_session_id(".."));
        assert!(valid_session_id("..."));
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

    fn memory_session(conn_id: Option<u64>, last_seen: u64) -> SessionEntry {
        SessionEntry {
            pi_pid: 1,
            conn_id,
            cwd: Some("/work/somewhere/in/a/project".into()),
            extension_version: Some("9.9.9".into()),
            protocol: Some(PROTOCOL),
            connected_at: 1,
            last_seen,
            activity: 0,
            ended_clean: false,
        }
    }

    fn running_task(st: &mut DaemonState, sid: &str, task_id: &str) {
        let mut record = sample_shell(&st.home, task_id, 0, false);
        record.session_id = sid.into();
        let output = Arc::new(Mutex::new(task::OutputState::new(None, 0)));
        st.registry
            .tasks
            .insert(task_id.into(), TaskEntry::bare(record, output));
    }

    fn memory_state() -> Shared {
        let home = std::env::temp_dir().join(format!("pi-famulus-mem-{}", std::process::id()));
        Arc::new(Mutex::new(DaemonState::new(
            home.clone(),
            Registry::new(home),
            false,
        )))
    }

    /// The reply to one request, as it is queued for the connection's writer.
    async fn reply_to(state: &Shared, request: serde_json::Value) -> (usize, serde_json::Value) {
        let (tx, mut rx) = mpsc::channel(8);
        let req = parse_request(&serde_json::to_vec(&request).unwrap()).unwrap();
        dispatch(state.clone(), 1, req, tx).await;
        let frame = rx.recv().await.expect("a reply");
        (
            frame.bytes.len(),
            serde_json::from_slice(&frame.bytes).unwrap(),
        )
    }

    #[tokio::test]
    async fn status_names_the_children_held_as_alive() {
        // Its own home: parking writes records, which a shared one would keep.
        let home = std::env::temp_dir().join(format!("pi-famulus-warm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let state = Arc::new(Mutex::new(DaemonState::new(
            home.clone(),
            Registry::new(home.clone()),
            false,
        )));
        let request =
            serde_json::json!({"v": 1, "id": "s", "type": "status", "include_sessions": false});
        assert_eq!(
            reply_to(&state, request.clone()).await.1["warm_agents"],
            serde_json::json!([])
        );
        {
            let st = state.lock().unwrap();
            for id in ["ch_warm", "ch_parked", "ch_exiting"] {
                st.hosted.insert_warm_for_test(id, "p");
            }
            st.hosted.park("ch_parked", "request").unwrap();
            // Parked, its process not yet gone.
            st.hosted.park("ch_exiting", "request").unwrap();
            st.hosted.set_pid_for_test("ch_exiting", std::process::id());
        }
        assert_eq!(
            reply_to(&state, request).await.1["warm_agents"],
            serde_json::json!(["ch_exiting", "ch_warm"])
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn status_stays_within_a_frame_with_tens_of_thousands_of_sessions() {
        let state = memory_state();
        {
            let mut st = state.lock().unwrap();
            for i in 0..40_000u64 {
                st.sessions
                    .insert(format!("gone-{i:05}"), memory_session(None, 1_000 + i));
            }
            for i in 0..3u64 {
                st.sessions
                    .insert(format!("live-{i}"), memory_session(Some(100 + i), 1));
                st.sessions
                    .insert(format!("busy-{i}"), memory_session(None, 1));
                running_task(&mut st, &format!("busy-{i}"), &format!("sh_busy{i}"));
            }
        }

        let (len, reply) = reply_to(
            &state,
            serde_json::json!({"v": PROTO_VERSION, "id": "1", "type": "status"}),
        )
        .await;

        assert!(len <= MAX_FRAME_SIZE as usize, "{len}");
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["sessions_truncated"], true);
        assert_eq!(
            reply["session_counts"],
            serde_json::json!({"connected": 3, "disconnected": 40_003, "total": 40_006})
        );
        let ids: Vec<&str> = reply["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["session_id"].as_str().unwrap())
            .collect();
        assert!(
            ids[..3].iter().all(|id| id.starts_with("live-")),
            "{:?}",
            &ids[..6]
        );
        assert!(
            ids[3..6].iter().all(|id| id.starts_with("busy-")),
            "{:?}",
            &ids[..6]
        );
        // Then the disconnected ones, the most recently seen first.
        assert_eq!(ids[6..8], ["gone-39999", "gone-39998"]);

        let (_, reply) = reply_to(
            &state,
            serde_json::json!({"v": PROTO_VERSION, "id": "2", "type": "status",
                "include_disconnected": false}),
        )
        .await;
        assert_eq!(reply["sessions"].as_array().unwrap().len(), 6);
        assert_eq!(reply.get("sessions_truncated"), None);

        let (_, reply) = reply_to(
            &state,
            serde_json::json!({"v": PROTO_VERSION, "id": "3", "type": "status",
                "include_sessions": false}),
        )
        .await;
        assert_eq!(reply["sessions"], serde_json::json!([]));
        assert_eq!(reply["session_counts"]["total"], 40_006);
    }

    #[tokio::test]
    async fn only_the_latest_disconnected_sessions_without_work_stay_in_memory() {
        let state = memory_state();
        let (tx, _rx) = mpsc::channel(8);
        let die = Arc::new(Notify::new());
        let written: Written = Arc::new(Mutex::new(HashMap::new()));
        let writer = tokio::spawn(std::future::pending::<()>()).abort_handle();
        let connect = |sid: String| {
            register_conn(
                &state,
                &tx,
                &die,
                &written,
                &writer,
                ClientKind::Extension,
                Some(sid),
                Some(1),
                HelloInfo {
                    cwd: None,
                    extension_version: None,
                    protocol: Some(PROTOCOL),
                    role: ConnRole::Parent,
                    child_id: None,
                    token: None,
                    session_file: None,
                    pi_version: None,
                },
            )
            .unwrap()
        };
        let disconnect = |conn: u64| remove_conn(&mut state.lock().unwrap(), conn, "closed");

        // The three that must outlive every other are also the oldest.
        let live = connect("live".into());
        disconnect(connect("busy".into()));
        disconnect(connect("parent".into()));
        {
            let mut st = state.lock().unwrap();
            running_task(&mut st, "busy", "sh_busy");
            st.hosted.insert_warm_for_test("ch_warm", "parent");
            for sid in ["live", "busy", "parent"] {
                st.sessions.get_mut(sid).unwrap().last_seen = 0;
            }
        }
        let cap = DISCONNECTED_SESSIONS_MEM_MAX;
        for i in 0..cap + 20 {
            let sid = format!("s{i:04}");
            disconnect(connect(sid.clone()));
            state
                .lock()
                .unwrap()
                .sessions
                .get_mut(&sid)
                .unwrap()
                .last_seen = 10 + i as u64;
        }
        disconnect(connect("last".into()));

        let st = state.lock().unwrap();
        assert_eq!(st.sessions["live"].conn_id, Some(live));
        for sid in ["busy", "parent", "last"] {
            assert!(st.sessions.contains_key(sid), "{sid} was dropped");
        }
        // cap without work, plus one connected and two with work.
        assert_eq!(st.sessions.len(), cap + 3);
        assert!(!st.sessions.contains_key("s0020"));
        assert!(st.sessions.contains_key("s0021"));
    }

    #[tokio::test]
    async fn a_session_sweep_starts_by_pruning_memory() {
        let state = memory_state();
        let cap = DISCONNECTED_SESSIONS_MEM_MAX;
        {
            let mut st = state.lock().unwrap();
            for i in 0..cap + 10 {
                st.sessions
                    .insert(format!("s{i:04}"), memory_session(None, i as u64));
            }
        }
        retention::run_session_gc(&state, u64::MAX, u64::MAX, usize::MAX);
        let st = state.lock().unwrap();
        assert_eq!(st.sessions.len(), cap);
        assert!(!st.sessions.contains_key("s0009"));
    }

    fn long_shell(state: &Shared, task_id: &str, command: String) {
        let home = state.lock().unwrap().home.clone();
        let out_path = registry::task_output_path(&home, "sess", task_id);
        std::fs::create_dir_all(out_path.parent().unwrap()).unwrap();
        let shell = QueuedShell {
            task_id: task_id.into(),
            session_id: "sess".into(),
            conn_id: 1,
            kind: TaskKind::Shell,
            command,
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
        enqueue_shell(state, shell).unwrap();
    }

    #[tokio::test]
    async fn a_long_command_is_cut_in_the_record_and_kept_whole_to_run() {
        let state = memory_state();
        let command = format!("echo {}", "x".repeat(MAX_RECORD_COMMAND_BYTES));
        long_shell(&state, "sh_long_queued", command.clone());

        let st = state.lock().unwrap();
        let record = &st.registry.tasks["sh_long_queued"].record;
        assert!(record.command.len() <= MAX_RECORD_COMMAND_BYTES);
        assert!(record.command.starts_with("echo xxx"));
        let path = registry::task_json_path(&st.home, "sess", "sh_long_queued");
        let saved: TaskRecord = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(saved.command, record.command);
        assert_eq!(st.load_queue[0].command, command);
    }

    /// macOS only: Linux refuses any single argument over 128 KiB.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_long_command_runs_whole_and_is_announced_cut() {
        let state = memory_state();
        let (tx, mut rx) = mpsc::channel(64);
        let writer = tokio::spawn(std::future::pending::<()>());
        install_test_session(&state, tx, writer.abort_handle());
        let filled = MAX_RECORD_COMMAND_BYTES + 1;
        long_shell(
            &state,
            "sh_long_run",
            format!("v={}; printf %s ${{#v}}", "x".repeat(filled)),
        );
        handle_admit_queued(&state, 1, "sh_long_run").unwrap();
        handle_wait(&state, 1, "sh_long_run", 10_000).await.unwrap();

        let output = handle_output(&state, 1, "sh_long_run", 0, 100).unwrap();
        assert_eq!(output.chunk, filled.to_string());
        let record = state.lock().unwrap().registry.tasks["sh_long_run"]
            .record
            .clone();
        assert!(record.command.len() <= MAX_RECORD_COMMAND_BYTES);
        let started = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|f| serde_json::from_slice::<serde_json::Value>(&f.bytes).unwrap())
            .find(|e| e["event"] == "task_started")
            .expect("task_started");
        assert_eq!(started["command"], record.command.as_str());
        writer.abort();
    }

    /// What a client reads when these frames are written to its connection.
    async fn written(frames: Vec<OutFrame>) -> Vec<serde_json::Value> {
        let (tx, rx) = mpsc::channel(frames.len());
        for frame in frames {
            assert!(tx.try_send(frame).is_ok());
        }
        drop(tx);
        let (mut client, daemon) = tokio::io::duplex(64 * 1024);
        let live = CountGuard::new(&Default::default());
        let writer = tokio::spawn(writer_task(daemon, rx, Default::default(), live));
        let mut read = Vec::new();
        while let Some(bytes) = read_frame(&mut client).await.unwrap() {
            read.push(serde_json::from_slice(&bytes).unwrap());
        }
        writer.await.unwrap();
        read
    }

    #[tokio::test]
    async fn a_reply_too_large_for_a_frame_is_answered_with_an_error() {
        let big = "x".repeat(MAX_FRAME_SIZE as usize);

        let read = written(vec![
            encode_ok("1", &serde_json::json!({ "rows": big })),
            encode_error("2", E_BAD_REQUEST, &format!("unknown session {big}")),
            encode_ok("3", &UnitOk {}),
        ])
        .await;

        let ids: Vec<&str> = read.iter().map(|r| r["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["1", "2", "3"]);
        assert_eq!(read[0]["error"]["code"], E_INTERNAL);
        assert_eq!(read[1]["error"]["code"], E_INTERNAL);
        assert_eq!(read[2]["ok"], true);
    }

    fn delivered_record(record: serde_json::Value) -> (usize, serde_json::Value) {
        let frame = encode_event(&EventKind::AgentRpc {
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

        let frame = encode_event(&EventKind::AgentRpc {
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
            let frame = encode_event(&event);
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

        let frame = encode_event(&EventKind::AgentUi {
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
                let sent = readable(&encode_event(&event)).expect("readable");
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
        let sent = readable(&encode_event(&event)).expect("readable");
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

        let sent = readable(&encode_event(&event)).expect("readable");
        assert_eq!(sent.get("monitor_records"), None);
        assert_eq!(sent["monitor_records_dropped"], 3_000);
        // Whole: the client frames the lines from it.
        assert_eq!(sent["chunk"], "c".repeat(100_000));
        assert_eq!(sent["next_cursor"], 100_000);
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
                match readable(&encode_event(&event)) {
                    Ok(sent) => assert_eq!(sent["event"], name.as_str()),
                    Err(e) => wrong.push(format!("{name}, {} bytes of text: {e}", text.len())),
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A cross-session message is not cut: its sender is told.
    #[tokio::test]
    async fn an_oversized_cross_session_message_is_refused_to_its_sender() {
        let (out, mut rx) = mpsc::channel(1);
        let (written, refused) = tokio::sync::oneshot::channel();
        let push = crate::intercom::Push {
            value: serde_json::json!({"body": "x".repeat(MAX_FRAME_SIZE as usize)}),
            written: Some(written),
            fence: None,
        };

        assert!(relay_push(push, &out).await);

        assert!(refused.await.unwrap().unwrap_err().contains("4 MiB"));
        assert!(rx.try_recv().is_err());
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

    /// A fake pi for a hosted child: `die` fails after its turn, anything else
    /// is answered with itself and settles.
    #[cfg(unix)]
    const ECHO_PI: &str = r#"
import json, sys, os
def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
for raw in sys.stdin:
    msg = json.loads(raw)
    rid, kind = msg.get("id"), msg.get("type")
    data = {}
    if kind == "get_state":
        data = {"sessionFile": os.environ["FAKE_SESSION_FILE"], "isStreaming": False}
    emit({"type": "response", "id": rid, "command": kind, "success": True, "data": data})
    if kind == "prompt":
        if msg["message"] == "die":
            sys.exit(3)
        emit({"type": "agent_start"})
        emit({"type": "message_end", "message": {"role": "assistant", "content": [{"type": "text", "text": msg["message"]}]}})
        emit({"type": "agent_settled", "aborted": False})
"#;

    #[cfg(unix)]
    async fn spawn_echo(home: &std::path::Path, hosted: &crate::hosted::Hosted, id: &str) {
        let script = home.join("echo-pi.py");
        std::fs::write(&script, ECHO_PI).unwrap();
        let mut env: HashMap<String, String> = std::env::vars().collect();
        env.insert(
            "FAKE_SESSION_FILE".into(),
            home.join(format!("{id}.jsonl")).display().to_string(),
        );
        let argv = vec!["python3".into(), script.display().to_string()];
        hosted
            .spawn(
                "sess",
                id,
                "r",
                "worker",
                argv,
                "/tmp".into(),
                env,
                None,
                Conversation::Unsaid,
            )
            .await
            .unwrap();
    }

    #[cfg(unix)]
    fn echo_home(tag: &str) -> (PathBuf, Shared) {
        let home = std::env::temp_dir().join(format!(
            "pi-famulus-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&home).unwrap();
        let state = Arc::new(Mutex::new(DaemonState::new(
            home.clone(),
            Registry::new(home.clone()),
            false,
        )));
        (home, state)
    }

    #[cfg(unix)]
    async fn say(hosted: &crate::hosted::Hosted, id: &str, text: &str) {
        hosted
            .rpc(id, "prompt", text, "parent", None, Conversation::Unsaid)
            .await
            .unwrap();
    }

    /// Every frame up to and including the first that says `mark`.
    #[cfg(unix)]
    async fn frames_up_to(rx: &mut mpsc::Receiver<OutFrame>, mark: &str) -> Vec<String> {
        let mut frames = Vec::new();
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(10), rx.recv())
                .await
                .expect("the mark never arrived")
                .unwrap();
            let text = String::from_utf8_lossy(&frame.bytes).into_owned();
            let done = text.contains(mark);
            frames.push(text);
            if done {
                return frames;
            }
        }
    }

    #[cfg(unix)]
    async fn until_true(mut done: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("never happened");
    }

    /// What the old process said is still on its way to the watchers when the
    /// child is started again: they are told none of it. The connection the
    /// old process opened no longer speaks for the child.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_notice_still_queued_at_a_replacement_is_not_delivered() {
        let (home, state) = echo_home("queued-notice");
        let hosted = state.lock().unwrap().hosted.clone();
        let id = "ch_0800000a";
        spawn_echo(&home, &hosted, id).await;
        hosted.set_child_conn(id, Some(7));
        say(&hosted, id, "OLD_RESULT").await;
        // The reader has taken the whole turn; nothing delivers it yet.
        until_true(|| {
            hosted
                .lookup(Some(id), None)
                .is_some_and(|c| c.last_settle.as_deref() == Some("completed"))
        })
        .await;
        assert!(!hosted.is_retired_conn(id, 7));
        hosted.park(id, "test").unwrap();
        spawn_echo(&home, &hosted, id).await;
        assert!(hosted.is_retired_conn(id, 7));
        let writer = tokio::spawn(std::future::pending::<()>()).abort_handle();
        let (tx, mut rx) = mpsc::channel(256);
        install_test_session(&state, tx, writer);

        start_agent_loops(&state);
        say(&hosted, id, "NEW_MARK").await;
        let frames = frames_up_to(&mut rx, "NEW_MARK").await;

        assert!(
            !frames.iter().any(|f| f.contains("OLD_RESULT")),
            "{frames:?}"
        );
        assert!(
            !frames.iter().any(|f| f.contains("agent_settled")),
            "an old settle was delivered: {frames:?}"
        );
        hosted.park(id, "test").unwrap();
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The queue hands a shell to a spawn outside the state lock, where a
    /// stop can still find it queued: it must not start after that.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_shell_stopped_after_it_left_the_queue_is_not_started() {
        let (home, state) = echo_home("left-queue");
        let writer = tokio::spawn(std::future::pending::<()>()).abort_handle();
        let (tx, _rx) = mpsc::channel(256);
        install_test_session(&state, tx, writer);
        std::fs::write(home.join("config.json"), r#"{"loadPolicy":"host"}"#).unwrap();
        let marker = home.join("ran");
        let queued = QueuedShell {
            task_id: "sh_left".into(),
            session_id: "sess".into(),
            conn_id: 1,
            kind: TaskKind::Shell,
            command: format!("touch '{}'", marker.display()),
            cwd: "/tmp".into(),
            env: std::env::vars().collect(),
            timeout_ms: None,
            origin: None,
            key: None,
            label: None,
            shell: None,
            script_lease: None,
            out_path: home.join("out"),
            queued_at_ms: 1,
        };
        enqueue_shell(&state, queued).unwrap();
        let taken = state.lock().unwrap().load_queue.pop_front().unwrap();
        handle_stop(&state, 1, "sh_left", None).unwrap();

        let started = spawn_queued_shell(&state, taken, 0).unwrap();

        assert_eq!(started.pid, 0, "a stopped shell was spawned");
        let record = state.lock().unwrap().registry.tasks["sh_left"]
            .record
            .clone();
        assert_eq!(record.status, TaskStatus::Killed);
        let on_disk = registry::load_all_records(&home);
        assert_eq!(on_disk[0].status, TaskStatus::Killed);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A failure delivered after the child was started again stops the shells
    /// of the failed process, not the replacement's.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_late_failure_does_not_stop_the_replacements_shells() {
        let (home, state) = echo_home("late-failure");
        // Both shells must run whatever the host's load: a queued one has no
        // process, and signalling group 0 would kill the test run itself.
        std::fs::write(home.join("config.json"), r#"{"maxLoad":"off"}"#).unwrap();
        let hosted = state.lock().unwrap().hosted.clone();
        let writer = tokio::spawn(std::future::pending::<()>()).abort_handle();
        let (tx, mut rx) = mpsc::channel(256);
        install_test_session(&state, tx, writer);
        let id = "ch_0800000b";
        let shell = || {
            let spec = StartSpec {
                kind: TaskKind::Shell,
                command: "sleep 60".into(),
                cwd: Some("/tmp".into()),
                env: std::env::vars().collect(),
                timeout_ms: None,
                origin: Some(crate::proto::Origin {
                    via: "child-bash".into(),
                    child_id: Some(id.into()),
                    run_id: Some("r".into()),
                }),
                key: None,
                label: None,
                shell: None,
                script_lease: None,
            };
            handle_start(&state, 1, spec).unwrap().task_id
        };
        let killed = |task: &str| state.lock().unwrap().registry.tasks[task].kill_requested;
        spawn_echo(&home, &hosted, id).await;
        let old_shell = shell();
        // Fails instead of answering.
        let _ = hosted
            .rpc(id, "prompt", "die", "parent", None, Conversation::Unsaid)
            .await;
        until_true(|| {
            hosted
                .lookup(Some(id), None)
                .is_some_and(|c| c.activity == "failed")
        })
        .await;
        tokio::time::sleep(Duration::from_millis(2)).await;
        spawn_echo(&home, &hosted, id).await;
        let new_shell = shell();

        start_agent_loops(&state);
        say(&hosted, id, "NEW_MARK").await;
        frames_up_to(&mut rx, "NEW_MARK").await;

        assert!(!killed(&new_shell), "the replacement's shell was stopped");
        assert!(
            killed(&old_shell),
            "the failed process left its shell running"
        );
        state
            .lock()
            .unwrap()
            .registry
            .tasks
            .get_mut(&new_shell)
            .unwrap()
            .request_kill("stopped:tool");
        let pid = state.lock().unwrap().registry.tasks[&new_shell].record.pid;
        assert_ne!(pid, 0, "the replacement's shell has no process");
        let _ = task::signal_group(pid, task::SIGKILL);
        hosted.park(id, "test").unwrap();
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A child whose record was reclaimed and built again does not get the
    /// number of an earlier process of it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_reclaimed_child_is_not_numbered_again() {
        let (home, state) = echo_home("numbered");
        let hosted = state.lock().unwrap().hosted.clone();
        let id = "ch_0800000c";
        spawn_echo(&home, &hosted, id).await;
        let first = hosted.process_of(id).unwrap();
        hosted.park(id, "test").unwrap();
        until_true(|| !hosted.reclaim_records(Some(0)).is_empty()).await;
        spawn_echo(&home, &hosted, id).await;

        assert!(hosted.process_of(id).unwrap() > first);
        hosted.park(id, "test").unwrap();
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A daemon over a home of its own, on the manual clock.
    #[cfg(unix)]
    fn upgrading_daemon(tag: &str) -> (PathBuf, Shared) {
        let home =
            std::env::temp_dir().join(format!("pi-famulus-upgrade-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let mut st = DaemonState::new(home.clone(), Registry::new(home.clone()), false);
        st.clock = crate::clock::Clock::manual_for_test();
        (home, Arc::new(Mutex::new(st)))
    }

    /// An upgrade past its preflight that will not be able to exec.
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

    /// Step the manual clock until `ready`.
    #[cfg(unix)]
    async fn step_until(state: &Shared, what: &str, mut ready: impl FnMut() -> bool) {
        let clock = state.lock().unwrap().clock.clone();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !ready() {
            assert!(std::time::Instant::now() < deadline, "timed out: {what}");
            clock
                .manual()
                .unwrap()
                .advance(IDLE_SHUTDOWN.as_millis() as u64);
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Nothing of an upgrade that is over keeps the daemon from idling out.
    /// The shutdown that ended it, if any, is withdrawn to see that.
    #[cfg(unix)]
    async fn idle_exit_arms_again(state: &Shared) {
        {
            let mut st = state.lock().unwrap();
            assert!(!st.upgrade_pending && !st.upgrade_claimed && !st.upgrading);
            st.shutdown = false;
        }
        maybe_arm_idle_timer(state);
        step_until(state, "the idle exit", || state.lock().unwrap().shutdown).await;
    }

    /// A descriptor to stand for the listener and the lock.
    #[cfg(unix)]
    fn some_fd(home: &Path) -> std::fs::File {
        std::fs::File::create(home.join("fd")).unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_shutdown_decided_at_preflight_leaves_the_upgrade_not_ready() {
        let (home, state) = upgrading_daemon("preflight");
        state.lock().unwrap().upgrade_pending = true;
        // The idle exit is allowed while the new program is checked.
        maybe_arm_idle_timer(&state);
        step_until(&state, "the idle exit", || state.lock().unwrap().shutdown).await;

        let found = Ok((home.join("no-such-binary"), "next".into()));
        crate::handover::preflight_done(&state, "test".into(), found);

        assert!(state.lock().unwrap().upgrade_ready.is_none());
        assert!(!crate::handover::request(&state, "test"));
        idle_exit_arms_again(&state).await;
        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_preflight_leaves_the_idle_exit_to_arm_again() {
        let (home, state) = upgrading_daemon("unfit");
        state.lock().unwrap().upgrade_pending = true;

        crate::handover::preflight_done(&state, "test".into(), Err("unfit".into()));

        idle_exit_arms_again(&state).await;
        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_daemon_shutting_down_does_not_claim_a_ready_upgrade() {
        let (home, state) = upgrading_daemon("claim");
        ready_upgrade(&state);
        state.lock().unwrap().shutdown = true;

        assert!(crate::handover::claim(&state).is_none());

        idle_exit_arms_again(&state).await;
        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_idle_timer_that_fires_under_a_claimed_upgrade_does_not_shut_down() {
        let (home, state) = upgrading_daemon("idle-claimed");
        maybe_arm_idle_timer(&state);
        ready_upgrade(&state);
        assert!(crate::handover::claim(&state).is_some());

        step_until(&state, "the idle timer", || {
            state.lock().unwrap().idle_timer.is_none()
        })
        .await;

        assert!(!state.lock().unwrap().shutdown);
        // Nor does an idle period that starts now.
        maybe_arm_idle_timer(&state);
        assert!(state.lock().unwrap().idle_timer.is_none());
        // A second upgrade is not taken up beside it.
        assert!(!crate::handover::request(&state, "test"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_shutdown_decided_before_the_switch_abandons_the_upgrade() {
        let (home, state) = upgrading_daemon("entry");
        ready_upgrade(&state);
        let ready = crate::handover::claim(&state).unwrap();
        state.lock().unwrap().shutdown = true;
        let file = some_fd(&home);
        let fd = std::os::fd::AsRawFd::as_raw_fd(&file);

        let error = crate::handover::perform(&state, fd, fd, ready).await;

        assert!(error.starts_with("abandoned"), "{error}");
        assert!(!state.lock().unwrap().hold_idle, "connections were closed");
        idle_exit_arms_again(&state).await;
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Decided while the quiesce waits for a request in flight.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_shutdown_decided_during_the_quiesce_stops_the_exec() {
        let (home, state) = upgrading_daemon("quiesce");
        ready_upgrade(&state);
        let ready = crate::handover::claim(&state).unwrap();
        let inflight = state.lock().unwrap().inflight.clone();
        inflight.store(1, std::sync::atomic::Ordering::SeqCst);
        let file = some_fd(&home);
        let fd = std::os::fd::AsRawFd::as_raw_fd(&file);
        let performing = crate::handover::perform(&state, fd, fd, ready);
        let decide = async {
            let deadline = std::time::Instant::now() + Duration::from_secs(4);
            while !state.lock().unwrap().upgrading {
                assert!(std::time::Instant::now() < deadline, "never paused");
                tokio::task::yield_now().await;
            }
            state.lock().unwrap().shutdown = true;
            inflight.store(0, std::sync::atomic::Ordering::SeqCst);
        };

        let (error, ()) = tokio::join!(performing, decide);

        assert!(error.starts_with("abandoned"), "{error}");
        assert!(!crate::handover::file_path(&home).exists());
        state.lock().unwrap().hold_idle = false;
        idle_exit_arms_again(&state).await;
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A task that prints after `go` appears more than its pipe holds: it can
    /// only exit while somebody reads it.
    #[cfg(unix)]
    async fn start_a_task_that_waits_for_go(
        home: &Path,
        state: &Shared,
    ) -> (tokio::net::UnixStream, String) {
        use tokio::io::AsyncReadExt;
        let listener = crate::ipc::bind(home).await.unwrap();
        let socket = crate::lifecycle::socket_path(home);
        let mut client = tokio::net::UnixStream::connect(socket).await.unwrap();
        tokio::spawn(handle_conn(state.clone(), listener.accept().await.unwrap()));
        let hello = serde_json::json!({"v": 1, "id": "hello", "type": "hello",
            "client_kind": "extension", "session_id": "s", "pi_pid": std::process::id()});
        send_frame(&mut client, hello).await;
        let length = client.read_u32().await.unwrap();
        client
            .read_exact(&mut vec![0; length as usize])
            .await
            .unwrap();
        // It gives up after a while, so that a failing test leaves none behind.
        let command = "echo before; i=0; while [ ! -e go ] && [ $i -lt 600 ]; do sleep 0.05; \
             i=$((i+1)); done; echo after; head -c 200000 /dev/zero | tr '\\0' x; echo; echo last";
        let start = serde_json::json!({"v": 1, "id": "start", "type": "start", "kind": "shell",
            "command": command, "cwd": home, "env": {"PATH": "/usr/bin:/bin"}});
        send_frame(&mut client, start).await;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let printed = {
                let st = state.lock().unwrap();
                st.registry.tasks.iter().find_map(|(id, e)| {
                    (e.output.lock().unwrap().total_size >= 7).then(|| id.clone())
                })
            };
            if let Some(id) = printed {
                return (client, id);
            }
            assert!(std::time::Instant::now() < deadline, "nothing printed");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Run an upgrade that times out, then let the task go on: it must finish
    /// with all it printed.
    #[cfg(unix)]
    async fn time_out_an_upgrade_then_finish(home: &Path, state: &Shared, task_id: &str) {
        ready_upgrade(state);
        let ready = crate::handover::claim(state).unwrap();
        let file = some_fd(home);
        let fd = std::os::fd::AsRawFd::as_raw_fd(&file);
        let error = crate::handover::perform(state, fd, fd, ready).await;
        assert!(error.starts_with("quiesce timed out"), "{error}");

        std::fs::write(home.join("go"), "").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let (status, path) = {
                let st = state.lock().unwrap();
                let record = &st.registry.tasks[task_id].record;
                (record.status, record.output_path.clone())
            };
            let output = std::fs::read(path).unwrap_or_default();
            if status == TaskStatus::Completed && output.ends_with(b"\nlast\n") {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{status:?} with {} bytes read",
                output.len()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_task_is_still_read_after_an_upgrade_times_out_at_the_gate() {
        let (home, state) = upgrading_daemon("gate-read");
        let (_client, task_id) = start_a_task_that_waits_for_go(&home, &state).await;
        // A removal under way, which the gate cannot close around.
        let gate = state.lock().unwrap().gate.clone();
        let _step = gate.read_owned().await;
        time_out_an_upgrade_then_finish(&home, &state, &task_id).await;
        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_task_is_still_read_after_an_upgrade_cannot_end_a_child() {
        let (home, state) = upgrading_daemon("child-read");
        let (_client, task_id) = start_a_task_that_waits_for_go(&home, &state).await;
        let hosted = state.lock().unwrap().hosted.clone();
        hosted.insert_warm_for_test("ch_stuck", "p");
        // Nothing will report its exit, and there is nothing to signal it by.
        hosted.set_pid_for_test("ch_stuck", std::process::id());
        time_out_an_upgrade_then_finish(&home, &state, &task_id).await;
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The new image would know nothing of a process left running.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_upgrade_is_abandoned_while_a_childs_process_cannot_be_ended() {
        let (home, state) = upgrading_daemon("unending");
        let hosted = state.lock().unwrap().hosted.clone();
        hosted.insert_warm_for_test("ch_stuck", "p");
        // Nothing will report its exit, and there is nothing to signal it by.
        hosted.set_pid_for_test("ch_stuck", std::process::id());
        ready_upgrade(&state);
        let ready = crate::handover::claim(&state).unwrap();
        let file = some_fd(&home);
        let fd = std::os::fd::AsRawFd::as_raw_fd(&file);

        let error = crate::handover::perform(&state, fd, fd, ready).await;

        assert!(error.starts_with("quiesce timed out"), "{error}");
        assert!(!state.lock().unwrap().upgrading, "not serving");
        assert!(!crate::handover::file_path(&home).exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    async fn send_frame(client: &mut tokio::net::UnixStream, body: serde_json::Value) {
        use tokio::io::AsyncWriteExt;
        let body = serde_json::to_vec(&body).unwrap();
        client.write_u32(body.len() as u32).await.unwrap();
        client.write_all(&body).await.unwrap();
    }

    /// The pause drops the requests under way and those that follow, so a
    /// quiesce that times out must not leave their connection open.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_upgrade_that_times_out_leaves_no_dropped_request_waiting() {
        use tokio::io::AsyncReadExt;
        let (home, state) = upgrading_daemon("q");
        let listener = crate::ipc::bind(&home).await.unwrap();
        let socket = crate::lifecycle::socket_path(&home);
        let mut client = tokio::net::UnixStream::connect(socket).await.unwrap();
        tokio::spawn(handle_conn(state.clone(), listener.accept().await.unwrap()));
        let hello = serde_json::json!({"v": 1, "id": "hello", "type": "hello",
            "client_kind": "extension", "session_id": "s", "pi_pid": std::process::id()});
        send_frame(&mut client, hello).await;
        let length = client.read_u32().await.unwrap();
        client
            .read_exact(&mut vec![0; length as usize])
            .await
            .unwrap();
        // Before the pause: a start whose process never answers.
        let spawn = serde_json::json!({"v": 1, "id": "before", "type": "agent_spawn",
            "child_id": "ch_q", "run_id": "r", "name": "n",
            "argv": ["/bin/sleep", "30"], "cwd": "/", "env": {}});
        send_frame(&mut client, spawn).await;
        let hosted = state.lock().unwrap().hosted.clone();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while hosted.process_of("ch_q").is_none() {
            assert!(std::time::Instant::now() < deadline, "never started");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // A removal under way, which the gate cannot close around.
        let gate = state.lock().unwrap().gate.clone();
        let step = gate.read_owned().await;
        ready_upgrade(&state);
        let ready = crate::handover::claim(&state).unwrap();
        let file = some_fd(&home);
        let fd = std::os::fd::AsRawFd::as_raw_fd(&file);
        let performing = crate::handover::perform(&state, fd, fd, ready);
        let during = async {
            while !state.lock().unwrap().upgrading {
                tokio::task::yield_now().await;
            }
            let list = serde_json::json!({"v": 1, "id": "during", "type": "list"});
            send_frame(&mut client, list).await;
        };

        let (error, ()) = tokio::join!(performing, during);
        drop(step);

        assert!(error.starts_with("quiesce timed out"), "{error}");
        let mut left = Vec::new();
        let closed =
            tokio::time::timeout(Duration::from_secs(5), client.read_to_end(&mut left)).await;
        let answered = String::from_utf8_lossy(&left);
        assert!(
            closed.is_ok() || (answered.contains("\"before\"") && answered.contains("\"during\"")),
            "left waiting on a live connection: {answered}"
        );
        let child = hosted.lookup(Some("ch_q"), None).unwrap();
        assert_eq!(child.activity, "idle");
        assert_eq!(child.residency, "parked");
        assert!(state.lock().unwrap().hold_idle, "no time to reconnect in");
        hosted.end_all().await;
        let _ = std::fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_stop_signal_during_an_upgrade_stops_the_exec() {
        let (home, state) = upgrading_daemon("signal");
        ready_upgrade(&state);
        let ready = crate::handover::claim(&state).unwrap();
        let file = some_fd(&home);
        let fd = std::os::fd::AsRawFd::as_raw_fd(&file);
        let performing = crate::handover::perform(&state, fd, fd, ready);

        let error =
            crate::handover::unless_signalled(&state, std::future::ready(()), performing).await;

        assert!(error.starts_with("abandoned"), "{error}");
        assert!(state.lock().unwrap().shutdown);
        let _ = std::fs::remove_dir_all(&home);
    }
}
