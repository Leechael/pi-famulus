use super::commands::DEFAULT_MEMBER_VALIDITY_MS;
use super::outbox::Outbox;
use super::handshake::{
    accept_wire2, base64_decode, base64_encode, dial_wire2, keep, Direction, HandshakeError, Keep,
    LocalIdentity,
};
use super::identity::{
    self, fingerprint, install_own_member, load_issued, load_mesh, mesh_dir_stamp, mesh_id,
    own_membership_write, own_registry_write, renewal_due, renewal_due_at, root_key_present,
    store_issued, CredentialKind, MeshIdentity, MeshStamp, RootAuthority, SKEW_MS,
};
use crate::intercom::config::MeshPeer;
use crate::intercom::engine::{self, BACKOFF_MIN};
use crate::intercom::frame::{Backlog, MAX_FRAME};
use crate::intercom::link::LinkId;
use crate::intercom::{str_field, Shared, State};
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Notify, Semaphore};
use std::sync::atomic::Ordering;
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Message};

/// Concurrent pre-admission TCP handshakes. A mesh is a handful of
/// machines; 8 covers a reconnect storm; over the cap, new TCP is closed
/// immediately.
pub const PRE_ADMISSION_LIMIT: usize = 8;
/// Pending handshakes from one source IP. One host cannot fill the global cap.
pub const PRE_ADMISSION_PER_SOURCE: usize = 2;
/// Wait for a TLS ClientHello before spending the 15s handshake budget.
pub const FIRST_BYTE_MS: u64 = 3_000;
/// A dead idle link is found within `PING_INTERVAL_MS + PONG_WAIT_MS`.
pub const PING_INTERVAL_MS: u64 = 10_000;
/// The silence that ends a link once a ping is out. Any frame or byte from the
/// peer starts it again, and it does not run while our own writes are on the
/// way (`Traffic`).
pub const PONG_WAIT_MS: u64 = 20_000;
/// A deadline looked at this long after it was due says that we were away
/// (asleep, or stalled), not that the peer was silent.
const LATE_TICK_MS: u64 = 1_000;
/// The wait for the one ping sent to check a link after this machine woke up.
const WAKE_PONG_WAIT_MS: u64 = 5_000;
const PING_INTERVAL: Duration = Duration::from_millis(PING_INTERVAL_MS);
#[cfg(test)]
const PONG_WAIT: Duration = Duration::from_millis(PONG_WAIT_MS);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const CLOSE_FLUSH_TIMEOUT: Duration = Duration::from_millis(100);
const RECEIPT_PUSH_TIMEOUT: Duration = Duration::from_secs(1);
/// The receipts a connection takes in ahead of the worker that passes them
/// on. Its peer writes all it held for this device when the connection
/// starts, `RECEIPTS_HELD` at most, and others as they are made.
const RECEIPT_LANE: usize = 64 + crate::intercom::link::RECEIPTS_HELD;
/// The sends that all connections together have read and not answered yet.
/// Each connection keeps its own in the order it read them, for the worker
/// that queues them for their targets one at a time; all of them count
/// here. A send is read as a frame of at most `MAX_FRAME`, so what waits in
/// front of the delivery queues is 64 frames, 64 MiB as read, however many
/// connections there are. One more is refused: the sender is told to retry.
const SENDS_PENDING: usize = engine::REMOTE_OP_TASKS;
const REFUSAL_LOG_MS: u64 = 10_000;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HEALTHY_SESSION_MS: u64 = 30_000;
const SNAPSHOT_DEBOUNCE_MS: u64 = 250;
const SNAPSHOT_REFRESH_MS: u64 = 3_000;
/// How long a connection is still read after a newer one of the same device
/// replaced it. While bytes still arrive on it, a frame the peer queued before
/// it learned of the replacement is on the way, and the wait starts again.
pub const DRAIN_GRACE_MS: u64 = 5_000;
/// The most a replaced connection is read: WRITE_TIMEOUT and MAX_FRAME at
/// MIN_LINK_BYTES_PER_SEC, after which the peer's writer has given it up.
const DRAIN_MOST_MS: u64 = 37_000;

#[derive(Clone, Debug)]
struct Arbitration {
    generation: u64,
    direction: Direction,
    #[allow(dead_code)]
    started_ms: u64,
    id: LinkId,
}

#[derive(Debug)]
pub(in crate::intercom) struct MeshLive {
    pub state: String,
    pub reason: String,
    pub listener: String,
    pub listener_retry_at_ms: Option<u64>,
    pub peers: Vec<PeerLive>,
    pub handshakes: u64,
    pub live_sockets: u64,
    pub mesh_links: usize,
    last_refusal: HashMap<String, u64>,
    pending_by_ip: HashMap<IpAddr, usize>,
    arbitration: HashMap<[u8; 32], Arbitration>,
    admitted_members: std::collections::HashSet<[u8; 32]>,
    /// The devices on their way in, each under the number of its admission.
    arriving: HashMap<u64, Arriving>,
    next_arrival: u64,
    /// Dial addresses the peer book lists for a device, address to
    /// fingerprint. A dialer started for the bare address waits while that
    /// device is linked. An address that only answered as a device is known
    /// by the row of that device, and only while its link runs through it.
    address_owner: HashMap<String, String>,
    next_generation: u64,
    pub(in crate::intercom) wake: Arc<Notify>,
    pub(in crate::intercom) peers_wake: Arc<Notify>,
    /// Starts the root's renewal round before its minute is over.
    renew_wake: Arc<Notify>,
    /// The name the registry has for the root itself that a renewal round
    /// was last started for, while the root does not run under it yet.
    renewed_as: Option<String>,
    pub(in crate::intercom) reconnect_epoch: u64,
    /// Counts the times this machine woke up (`Runtime::woke`).
    pub(in crate::intercom) wake_epoch: u64,
    /// The addresses in the peer book or the configuration that are paused,
    /// and the fingerprints of the devices they belong to.
    pub(in crate::intercom) paused: HashSet<String>,
    /// The devices and addresses to dial again now, whatever their backoff.
    pub(in crate::intercom) redial: HashSet<String>,
    pub bound: Option<super::net::Bound>,
    pub lan_discovery: String,
    pub local_not_after: Option<u64>,
    pub local_kind: Option<String>,
    pub renewal_due_at: Option<u64>,
    pub stamp: MeshStamp,
    live_identity: Option<Arc<std::sync::RwLock<Arc<LocalIdentity>>>>,
    pub is_root: bool,
    pub identity_gate: Arc<std::sync::Mutex<()>>,
    bundle: HashMap<String, Vec<u8>>,
    /// The newest statement of the root about which device it is on, as it
    /// was signed. It is checked again wherever it is used: it expires, and
    /// this machine may have gone to another mesh since.
    root_device: Option<Vec<u8>>,
    /// What became of the messages other devices sent, for the devices that
    /// have not been told yet.
    pub(in crate::intercom) receipts: crate::intercom::link::Receipts,
    /// The receipts of other devices that this one read and did not pass
    /// on, since the daemon started.
    receipts_dropped: ReceiptsDropped,
}

/// Receipts that this device read off a connection and did not pass on, for
/// a cause that is not in the receipt, by that cause. Its peer takes a
/// receipt for read once a ping it wrote after it is answered, and does not
/// write it again: one counted here is lost unless the connection ended
/// before that answer.
#[derive(Clone, Copy, Debug, Default)]
struct ReceiptsDropped {
    /// The receipt lane of the connection was full.
    overflow: u64,
    /// The connection ended, or was no longer served, with the receipt in
    /// its lane or being passed on.
    connection_ended: u64,
    /// The session of a Claude sender did not take it in time. The receipt
    /// path of that session keeps its own record of the message, and passes
    /// a final status on again.
    native_timeout: u64,
    /// The write to the session of a Pi sender failed or was not confirmed
    /// in time, and the status of the message stays as it was.
    local_write_failed: u64,
}

impl MeshLive {
    /// What the newest statement held says, if it is valid at `now_ms`.
    fn stated_root(&self, root_spki: &[u8], now_ms: u64) -> Option<identity::RootDevice> {
        identity::verify_root_device(root_spki, self.root_device.as_deref()?, now_ms).ok()
    }

    /// The device known to be the root. A machine that has handed the root
    /// over knows better than a statement that still names it.
    pub(in crate::intercom) fn known_root(
        &self,
        root_spki: &[u8],
        own_fp: &str,
        now_ms: u64,
    ) -> Option<identity::RootDevice> {
        self.stated_root(root_spki, now_ms)
            .filter(|root| self.is_root || root.device_fp != own_fp)
    }
}

impl ReceiptsDropped {
    fn report(&self) -> Value {
        json!({
            "overflow": self.overflow,
            "connectionEnded": self.connection_ended,
            "nativeTimeout": self.native_timeout,
            "localWriteFailed": self.local_write_failed,
        })
    }
}

/// Count a receipt that this device read and does not pass on.
fn count_dropped_receipts(rt: &Shared, count: impl FnOnce(&mut ReceiptsDropped)) {
    // Another thread may have panicked with the state locked. The count is
    // taken all the same, also where a connection is being dropped.
    let mut state = rt
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    count(&mut state.mesh.receipts_dropped);
}

/// The receipts a connection has read and not passed on yet. Those still
/// here when the connection goes are counted as dropped.
struct ReceiptLane {
    rt: Shared,
    read: mpsc::Receiver<Value>,
    /// One was taken from the lane and is not passed on yet.
    in_hand: bool,
}

impl Drop for ReceiptLane {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        // One that the connection reads from now on is counted where it is
        // refused.
        self.read.close();
        let mut left = u64::from(self.in_hand);
        while self.read.try_recv().is_ok() {
            left += 1;
        }
        if left > 0 {
            count_dropped_receipts(&self.rt, |dropped| dropped.connection_ended += left);
        }
    }
}

impl Default for MeshLive {
    fn default() -> Self {
        Self {
            state: String::new(),
            reason: String::new(),
            listener: String::new(),
            listener_retry_at_ms: None,
            peers: Vec::new(),
            handshakes: 0,
            live_sockets: 0,
            mesh_links: 0,
            last_refusal: HashMap::new(),
            pending_by_ip: HashMap::new(),
            arbitration: HashMap::new(),
            admitted_members: std::collections::HashSet::new(),
            arriving: HashMap::new(),
            next_arrival: 0,
            address_owner: HashMap::new(),
            next_generation: 0,
            wake: Arc::new(Notify::new()),
            peers_wake: Arc::new(Notify::new()),
            renew_wake: Arc::new(Notify::new()),
            renewed_as: None,
            root_device: None,
            reconnect_epoch: 0,
            wake_epoch: 0,
            paused: HashSet::new(),
            redial: HashSet::new(),
            bound: None,
            lan_discovery: String::new(),
            local_not_after: None,
            local_kind: None,
            renewal_due_at: None,
            stamp: MeshStamp::default(),
            live_identity: None,
            is_root: false,
            identity_gate: Arc::new(std::sync::Mutex::new(())),
            bundle: HashMap::new(),
            receipts: Default::default(),
            receipts_dropped: Default::default(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(in crate::intercom) struct PeerLive {
    pub address: String,
    pub pinned: bool,
    pub configured: bool,
    pub state: String,
    pub reason: String,
    pub fingerprint: String,
    pub name: String,
    pub retry_at_ms: Option<u64>,
    pub tls_kx: String,
    pub rtt_ms: Option<u64>,
    /// The wire protocol of the link the device had last.
    pub wire: Option<u8>,
}

impl MeshLive {
    pub fn peer_up(&self, peer_id: &[u8; 32]) -> bool {
        self.arbitration.contains_key(peer_id)
    }

    /// This device's label as its mesh peers show it; empty outside a mesh.
    pub(in crate::intercom) fn local_label(&self) -> String {
        let local = self
            .live_identity
            .as_ref()
            .and_then(|slot| slot.read().ok());
        local.map_or_else(String::new, |local| {
            device_label(local.name(), local.device_spki())
        })
    }

    /// The mesh this machine is in, by the fingerprint of its root; empty
    /// outside a mesh.
    pub(in crate::intercom) fn local_root(&self) -> String {
        let local = self
            .live_identity
            .as_ref()
            .and_then(|slot| slot.read().ok());
        local.map_or_else(String::new, |local| fingerprint(local.root_spki()))
    }

    fn allocate_generation(&mut self) -> u64 {
        self.next_generation = self
            .next_generation
            .checked_add(1)
            .expect("mesh generation exhausted");
        self.next_generation
    }

    #[cfg(test)]
    pub(in crate::intercom) fn force_up(&mut self, peer_id: [u8; 32], id: LinkId) {
        self.arbitration.insert(
            peer_id,
            Arbitration {
                generation: 1,
                direction: Direction::Outbound,
                started_ms: 0,
                id,
            },
        );
    }

    pub fn report(&self) -> Value {
        json!({
            "state": self.state,
            "reason": self.reason,
            "listener": self.listener,
            "listenerRetryAt": self.listener_retry_at_ms,
            "handshakes": self.handshakes,
            "liveSockets": self.live_sockets,
            "liveGenerations": self.arbitration.len(),
            "meshLinks": self.mesh_links,
            "credentialKind": self.local_kind,
            "credentialNotAfter": self.local_not_after,
            "renewalDueAt": self.renewal_due_at,
            "receiptsDropped": self.receipts_dropped.report(),
            "peers": self.peers.iter().map(|peer| json!({
                "address": peer.address,
                "pinned": peer.pinned,
                "configured": peer.configured,
                "state": peer.state,
                "reason": peer.reason,
                "fingerprint": peer.fingerprint,
                "name": peer.name,
                "retryAt": peer.retry_at_ms,
                "wire": peer.wire,
            })).collect::<Vec<_>>(),
        })
    }
}

pub(in crate::intercom) struct MeshSnapshot {
    pub local: Option<Arc<LocalIdentity>>,
    pub reason: &'static str,
    pub not_after: Option<u64>,
    pub kind: Option<CredentialKind>,
    pub renewal_due_at: Option<u64>,
    pub stamp: MeshStamp,
    pub is_root: bool,
}

pub(in crate::intercom) fn load_snapshot(cfg: &crate::intercom::config::Config) -> MeshSnapshot {
    let stamp = identity::mesh_stamp(&cfg.state_dir);
    match load_mesh(&cfg.state_dir.join("mesh")) {
        MeshIdentity::Ready(loaded) => MeshSnapshot {
            is_root: loaded.root.is_some(),
            not_after: Some(loaded.not_after),
            kind: Some(loaded.kind),
            renewal_due_at: renewal_due_at(loaded.presentation.as_bytes()).ok(),
            local: Some(LocalIdentity::from_loaded(*loaded)),
            reason: "",
            stamp,
        },
        MeshIdentity::Absent => MeshSnapshot {
            is_root: false,
            local: None,
            reason: "absent",
            not_after: None,
            kind: None,
            renewal_due_at: None,
            stamp,
        },
        MeshIdentity::Corrupt(reason) => MeshSnapshot {
            is_root: false,
            local: None,
            reason,
            not_after: None,
            kind: None,
            renewal_due_at: None,
            stamp,
        },
    }
}

pub(in crate::intercom) fn mesh_configured(cfg: &crate::intercom::config::Config) -> bool {
    cfg.mesh.is_some() || identity::has_mesh_identity(&cfg.state_dir)
}

/// Residual DoS: a many-source attacker can still fill PRE_ADMISSION_LIMIT.
/// Acceptable for M1 on a LAN.
fn pre_admission_limit() -> usize {
    std::env::var("PI_FAMULUS_MESH_PRE_ADMISSION")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(PRE_ADMISSION_LIMIT)
}

fn per_source_limit() -> usize {
    std::env::var("PI_FAMULUS_MESH_PER_SOURCE")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(PRE_ADMISSION_PER_SOURCE)
}

fn first_byte_ms() -> u64 {
    std::env::var("PI_FAMULUS_MESH_FIRST_BYTE_MS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(FIRST_BYTE_MS)
}

async fn wait_admit_gate() {
    let Ok(path) = std::env::var("PI_FAMULUS_MESH_ADMIT_GATE") else {
        return;
    };
    let path = Path::new(&path);
    while !path.exists() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

struct MeshWork {
    deliveries: Arc<engine::Lanes<engine::MeshDelivery>>,
    ops: std::sync::Mutex<JoinSet<()>>,
    /// Room for `SENDS_PENDING` sends. A send has its place from when its
    /// connection reads it until the worker has answered it, or until the
    /// connection ends with it not yet answered.
    sends: Arc<Semaphore>,
}

impl MeshWork {
    fn new(rt: &Shared) -> Self {
        let deliveries = Arc::new(engine::delivery_lanes(rt));
        rt.state.lock().unwrap().incoming.replay.lanes = Arc::downgrade(&deliveries);
        Self {
            deliveries,
            ops: std::sync::Mutex::new(JoinSet::new()),
            sends: Arc::new(Semaphore::new(SENDS_PENDING)),
        }
    }
}

pub async fn supervise(rt: Shared) {
    // Accepted work belongs to the daemon, not to any socket generation or
    // identity reload. Dropping this pool on shutdown cancels outstanding work.
    let work = Arc::new(MeshWork::new(&rt));
    let mut stop = rt.stop.subscribe();
    loop {
        if *stop.borrow() {
            return;
        }
        let snapshot = load_snapshot(&rt.cfg);
        {
            let mut state = rt.state.lock().unwrap();
            state.mesh.stamp = snapshot.stamp.clone();
            state.mesh.is_root = snapshot.is_root;
            state.mesh.local_not_after = snapshot.not_after;
            state.mesh.renewal_due_at = snapshot.renewal_due_at;
            state.mesh.local_kind = snapshot.kind.map(|kind| match kind {
                CredentialKind::First => "first".into(),
                CredentialKind::Member => "member".into(),
            });
        }
        if rt.cfg.local_only {
            set_inactive(&rt, "local_only");
            wait_stamp_or_stop(&rt, &mut stop, &snapshot.stamp).await;
            continue;
        }
        let Some(local) = snapshot.local else {
            report_lost_identity(&rt);
            set_inactive(&rt, snapshot.reason);
            wait_stamp_or_stop(&rt, &mut stop, &snapshot.stamp).await;
            continue;
        };
        run(rt.clone(), local, &work).await;
    }
}

/// Says so in the log when the identity this bridge runs with is no longer
/// on disk. Whatever removed it, the machine is out of the mesh from here on.
pub(in crate::intercom) fn report_lost_identity(rt: &Shared) {
    let device = {
        let state = rt.state.lock().unwrap();
        let local = state.mesh.live_identity.as_ref().and_then(|slot| slot.read().ok());
        local.map(|local| fingerprint(local.device_spki()))
    };
    let dir = rt.cfg.state_dir.join("mesh");
    let (Some(device), MeshIdentity::Absent) = (device, load_mesh(&dir)) else {
        return;
    };
    mesh_log(&format!(
        "[{}] the mesh identity of device {device} is gone from {}: this machine is no longer in the mesh and must join it again (`mesh join`)",
        crate::proto::now_ms(),
        dir.display()
    ));
}

/// Receipts are owed to devices of the mesh this machine is in, the one
/// under `root`. Those held for devices of another are dropped.
fn keep_receipts_of(rt: &Shared, root: Option<&str>) {
    let dropped = rt.state.lock().unwrap().mesh.receipts.keep_mesh(root);
    if dropped > 0 {
        mesh_log(&format!(
            "dropped {dropped} receipts held for devices of a mesh this machine has left"
        ));
    }
}

fn set_inactive(rt: &Shared, reason: &str) {
    keep_receipts_of(rt, None);
    let mut state = rt.state.lock().unwrap();
    state.mesh.state = "inactive".into();
    state.mesh.reason = reason.into();
    state.mesh.listener = "unbound".into();
    state.mesh.bound = None;
    state.mesh.live_sockets = 0;
    // The machine takes no part in a mesh now, and is no longer named by one.
    state.mesh.live_identity = None;
    links_ended(&mut state.mesh.peers, None);
}

async fn wait_stamp_or_stop(
    rt: &Shared,
    stop: &mut tokio::sync::watch::Receiver<bool>,
    stamp: &identity::MeshStamp,
) {
    loop {
        if *stop.borrow() {
            return;
        }
        if &identity::mesh_stamp(&rt.cfg.state_dir) != stamp {
            return;
        }
        tokio::select! {
            _ = stop.changed() => return,
            _ = rt.clock.sleep("intercom-mesh-stamp", Duration::from_millis(250)) => {}
        }
    }
}

async fn run(rt: Shared, local: Arc<LocalIdentity>, work: &Arc<MeshWork>) {
    let listen = rt.cfg.effective_mesh_listen().to_string();
    let static_peers = rt
        .cfg
        .mesh
        .as_ref()
        .map(|mesh| mesh.peers.clone())
        .unwrap_or_default();
    let own_fp = fingerprint(local.device_spki());
    // An entry whose key is this machine's own is left out. Nothing else
    // tells the user why its address has no row, or one of another device.
    for peer in static_peers
        .iter()
        .filter(|peer| super::peers::device_fingerprint(&peer.key) == own_fp)
    {
        mesh_log(&format!(
            "{}: its key in mesh.peers is this machine's own, so the entry is left out; the address is dialled only for a device that the peer book records there",
            peer.address
        ));
    }
    let Registered { names: registered, revoked } = registered(local.identity_dir());
    let initial_targets = dial_targets(&rt, &static_peers, &own_fp, &revoked);
    {
        let mut state = rt.state.lock().unwrap();
        state.mesh.state = "active".into();
        state.mesh.reason.clear();
        state.mesh.bound = None;
        state.mesh.lan_discovery = if rt.cfg.lan_discovery_enabled()
            && !super::net::lan_discovery_disabled_by_env()
            && !rt.clock.is_manual()
        {
            "starting".into()
        } else {
            "off".into()
        };
        if state.mesh.local_kind.as_deref() == Some("first") {
            if let Some(not_after) = state.mesh.local_not_after {
                state.mesh.reason =
                    format!("first credential: connect to the root machine before {not_after}");
            }
        }
        state.mesh.listener = if listen.is_empty() {
            "unbound".into()
        } else {
            "binding".into()
        };
        state.mesh.peers = initial_targets
            .iter()
            .map(|target| PeerLive {
                address: target.peer.address.clone(),
                pinned: !target.peer.key.is_empty(),
                configured: target.configured,
                fingerprint: target.fingerprint.clone(),
                name: registered
                    .get(&target.fingerprint)
                    .unwrap_or(&target.name)
                    .clone(),
                state: "connecting".into(),
                ..PeerLive::default()
            })
            .collect();
        state.mesh.address_owner = initial_targets
            .iter()
            .filter(|target| !target.fingerprint.is_empty())
            .map(|target| (target.peer.address.clone(), target.fingerprint.clone()))
            .collect();
        state.mesh.live_identity = Some(Arc::new(std::sync::RwLock::new(local.clone())));
        state.mesh.paused = paused(&initial_targets);
    }
    keep_receipts_of(&rt, Some(&fingerprint(local.root_spki())));
    // The registry names the root's own device too. After a rename the
    // credential on disk still carries the former name: replace it before
    // any peer is shown it.
    if local
        .registry_name()
        .is_some_and(|name| name != local.name())
    {
        renew_self(&rt).await;
    }
    let inbound = Arc::new(tokio::sync::Mutex::new(JoinSet::new()));
    let mut stop = rt.stop.subscribe();
    let mut tasks = Vec::new();
    if !listen.is_empty() {
        let rt = rt.clone();
        let local = local.clone();
        let listen = listen.clone();
        let inbound = inbound.clone();
        let work = work.clone();
        tasks.push(tokio::spawn(async move {
            listener_loop(rt, local, listen, inbound, work).await;
        }));
    }
    let mut dialers: HashMap<String, Dialer> = HashMap::new();
    for target in initial_targets {
        dialers.insert(target.peer.address.clone(), Dialer::start(&rt, &local, target.peer, work));
    }
    if rt.cfg.lan_discovery_enabled()
        && !super::net::lan_discovery_disabled_by_env()
        && !rt.clock.is_manual()
    {
        let rt = rt.clone();
        let local = local.clone();
        tasks.push(tokio::spawn(async move {
            lan_discovery_loop(rt, local).await;
        }));
    }
    {
        let rt = rt.clone();
        tasks.push(tokio::spawn(async move {
            renew_loop(rt).await;
        }));
    }
    let peers_wake = rt.state.lock().unwrap().mesh.peers_wake.clone();
    loop {
        if *stop.borrow() {
            break;
        }
        let changed = {
            let gate = rt.state.lock().unwrap().mesh.identity_gate.clone();
            let _gate = gate.lock().unwrap();
            let state = rt.state.lock().unwrap();
            identity::mesh_stamp(&rt.cfg.state_dir) != state.mesh.stamp
        };
        // A registry that another process wrote is taken as it is now, and
        // the links and the listener stay. Any other change of the identity
        // files starts the mesh anew.
        if changed && !take_registry_change(&rt).await {
            break;
        }
        tokio::select! {
            _ = stop.changed() => break,
            _ = peers_wake.notified() => {
                sync_dynamic_dialers(&rt, &local, &static_peers, &own_fp, work, &mut dialers);
            }
            _ = rt.clock.sleep("intercom-mesh-stamp", Duration::from_millis(250)) => {}
        }
    }
    for (_, dialer) in dialers {
        dialer.abort();
        let _ = dialer.task.await;
    }
    for task in tasks {
        task.abort();
        let _ = task.await;
    }
    let mut inbound = inbound.lock().await;
    inbound.abort_all();
    while inbound.join_next().await.is_some() {}
    reset_aborted_links(&rt);
}

/// Take a change of the mesh directory that is one of the root's registry
/// alone, as `mesh invite`, `mesh rename` and `mesh revoke` make it: this
/// machine is the root it was, under the device key and the root key it
/// runs with. The links and the listener stay. A device that is revoked now
/// loses its link, every device goes by the name the registry has for it
/// now, and the renewal round starts at once, which issues a renamed device
/// its credential. False when anything else changed or the registry cannot
/// be read: the mesh then starts anew, which reads everything again.
async fn take_registry_change(rt: &Shared) -> bool {
    let rt = rt.clone();
    let taken = tokio::task::spawn_blocking(move || {
        let dir = rt.cfg.state_dir.join("mesh");
        let gate = rt.state.lock().unwrap().mesh.identity_gate.clone();
        let _gate = gate.lock().unwrap();
        let (previous, local) = {
            let state = rt.state.lock().unwrap();
            let local = state
                .mesh
                .live_identity
                .as_ref()
                .and_then(|slot| slot.read().ok().map(|local| local.clone()));
            (state.mesh.stamp.clone(), local)
        };
        // The stamp is read first, and the registry, the links and the
        // devices on their way in after it. What is written later than that
        // is seen by the next check, and a device whose admission begins
        // later asks the registry itself, as it is by then.
        let current = mesh_dir_stamp(&dir);
        if current == previous {
            return true;
        }
        if !own_registry_write(&previous, &current) {
            return false;
        }
        // A stamp holds times and lengths: the keys themselves are compared.
        let (Some(local), MeshIdentity::Ready(loaded)) = (local, load_mesh(&dir)) else {
            return false;
        };
        let same_keys =
            loaded.device.spki() == local.device_spki() && loaded.root_spki == local.root_spki();
        let Some(root) = loaded.root.as_ref().filter(|_| same_keys) else {
            return false;
        };
        let linked = linked_devices(&rt.state.lock().unwrap());
        let mut revoked = Vec::new();
        for (peer_id, spki) in linked {
            match root.is_revoked(&spki) {
                Ok(false) => {}
                Ok(true) => revoked.push((peer_id, spki)),
                Err(_) => return false,
            }
        }
        end_revoked(&rt, revoked);
        let mut state = rt.state.lock().unwrap();
        state.mesh.stamp = current;
        name_devices_from_registry(&mut state, &root.list());
        state.mesh.renew_wake.notify_one();
        // A device revoked now is no longer dialled or listed either.
        let revoked = root.revoked_devices();
        if state.mesh.peers.iter().any(|row| revoked.contains(&row.fingerprint)) {
            state.mesh.peers_wake.notify_one();
        }
        true
    });
    taken.await.unwrap_or(false)
}

/// The devices this machine is linked to and those on their way in, each
/// with its key. One on its way in that the registry was found to revoke
/// is dealt with, and is left out: the daemon's own writes of the registry
/// go on being taken as its own while that device's admission ends.
fn linked_devices(state: &State) -> Vec<([u8; 32], Vec<u8>)> {
    let spki = |row: &Arbitration| {
        state
            .links
            .try_get(row.id)
            .map(|link| link.mesh_peer_spki.clone())
    };
    let linked = state
        .mesh
        .arbitration
        .iter()
        .filter_map(|(peer_id, row)| Some((*peer_id, spki(row)?)));
    let arriving = state
        .mesh
        .arriving
        .values()
        .filter(|device| !device.revoked);
    linked
        .chain(arriving.map(|device| (device.peer_id, device.spki.clone())))
        .collect()
}

/// End the links of devices that the root's registry revokes, and log each
/// link that was still there to end. A device on its way in is marked, and
/// its admission shows no link.
fn end_revoked(rt: &Shared, revoked: Vec<([u8; 32], Vec<u8>)>) {
    for (peer_id, spki) in revoked {
        let ended = {
            let mut state = rt.state.lock().unwrap();
            for device in state
                .mesh
                .arriving
                .values_mut()
                .filter(|device| device.peer_id == peer_id)
            {
                device.revoked = true;
            }
            end_link(&mut state, peer_id)
        };
        if ended {
            let closed = fingerprint(&spki);
            mesh_log(&format!(
                "root closed the mesh link of {closed}: {}",
                identity::IdentityError::Revoked
            ));
        }
    }
}

/// A device on its way in: authenticated, with its admission under way and
/// no link yet. The root asks its registry about a device once, before its
/// link shows. A revocation that the root takes after that finds no link to
/// close, and a machine that becomes the root meanwhile has not asked a
/// registry at all. Both ask about the devices on their way in as they ask
/// about the linked ones (`linked_devices`), and mark those the registry
/// revokes (`end_revoked`): the link of a marked device does not show.
/// Nothing is read between showing a link and starting its session, so a
/// link that shows answers.
#[derive(Debug)]
struct Arriving {
    peer_id: [u8; 32],
    spki: Vec<u8>,
    revoked: bool,
}

/// Lists a device as one on its way in, until its link shows or its
/// admission ends without one.
struct Arrival {
    rt: Shared,
    number: u64,
}

impl Arrival {
    /// Returns whether this machine is the root as well, read under the lock
    /// that lists the device: a root asks its registry about the device
    /// next, and a machine that becomes the root later finds it listed.
    fn begin(rt: &Shared, spki: &[u8]) -> (Self, bool) {
        let mut state = rt.state.lock().unwrap();
        let number = state.mesh.next_arrival;
        state.mesh.next_arrival += 1;
        let device = Arriving {
            peer_id: mesh_id(spki),
            spki: spki.to_vec(),
            revoked: false,
        };
        state.mesh.arriving.insert(number, device);
        (
            Self {
                rt: rt.clone(),
                number,
            },
            state.mesh.is_root,
        )
    }

    /// The link of the device is about to show: whether the registry was
    /// found to revoke the device while it was on its way in.
    fn revoked(&self, state: &mut State) -> bool {
        state
            .mesh
            .arriving
            .remove(&self.number)
            .is_some_and(|device| device.revoked)
    }
}

impl Drop for Arrival {
    fn drop(&mut self) {
        let mut state = self
            .rt
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.mesh.arriving.remove(&self.number);
    }
}

/// End the link of a device whose socket is healthy: the root has revoked
/// it. The session of the link finds its connection gone and closes it.
/// Returns whether the device had a link.
fn end_link(state: &mut State, peer_id: [u8; 32]) -> bool {
    let Some(row) = state.mesh.arbitration.remove(&peer_id) else {
        return false;
    };
    state.mesh.admitted_members.remove(&peer_id);
    let fp = state
        .links
        .try_get(row.id)
        .map(|link| link.mesh_fingerprint.clone())
        .unwrap_or_default();
    settle_superseded(state, row.id);
    if !state.retains_mesh_link(row.id) {
        state.links.remove(row.id);
    }
    restamp_mesh_labels(state);
    state.mesh.mesh_links = state.links.mesh_count();
    if !fp.is_empty() {
        links_ended(&mut state.mesh.peers, Some(&fp));
    }
    true
}

/// The dialer of one address, and the key it was started with.
struct Dialer {
    key: String,
    task: tokio::task::JoinHandle<()>,
}

impl Dialer {
    fn start(rt: &Shared, local: &Arc<LocalIdentity>, peer: MeshPeer, work: &Arc<MeshWork>) -> Self {
        let (rt, local, work) = (rt.clone(), local.clone(), work.clone());
        Self {
            key: peer.key.clone(),
            task: tokio::spawn(async move { dialer_loop(rt, local, peer, work).await }),
        }
    }

    fn abort(&self) {
        self.task.abort();
    }
}

/// The addresses to dial: the configured ones and those in the peer book,
/// without those of the devices this root has `revoked`. An address that a
/// revoked device shares with another device is dialled for the other one.
fn dial_targets(
    rt: &Shared,
    static_peers: &[MeshPeer],
    own_fp: &str,
    revoked: &HashSet<String>,
) -> Vec<super::peers::DialTarget> {
    let mut book = super::peers::load_peers(&rt.cfg.state_dir);
    book.peers
        .retain(|peer| !revoked.contains(&super::peers::device_fingerprint(&peer.fingerprint)));
    let mut targets = super::peers::merged_dial_targets(static_peers, &book, own_fp);
    targets.retain(|target| !revoked.contains(&target.fingerprint));
    targets
}

/// The addresses of `targets` that are paused, and their devices.
fn paused(targets: &[super::peers::DialTarget]) -> HashSet<String> {
    let paused = targets.iter().filter(|target| target.paused);
    let keys = paused.flat_map(|target| [target.peer.address.clone(), target.owner.clone()]);
    keys.filter(|key| !key.is_empty()).collect()
}

fn sync_dynamic_dialers(
    rt: &Shared,
    local: &Arc<LocalIdentity>,
    static_peers: &[MeshPeer],
    own_fp: &str,
    work: &Arc<MeshWork>,
    dialers: &mut HashMap<String, Dialer>,
) {
    let Registered { names: registered, revoked } = registered(&rt.cfg.state_dir.join("mesh"));
    let targets = dial_targets(rt, static_peers, own_fp, &revoked);
    let redial = {
        let mut state = rt.state.lock().unwrap();
        state.mesh.paused = paused(&targets);
        std::mem::take(&mut state.mesh.redial)
    };
    let wanted: HashMap<String, super::peers::DialTarget> = targets
        .into_iter()
        .map(|t| (t.peer.address.clone(), t))
        .collect();
    dialers.retain(|addr, dialer| {
        let keep = wanted.get(addr).is_some_and(|target| {
            // A dialer that pins the address to a device it no longer
            // belongs to would refuse the one that has it now.
            let pinned = dialer.key.is_empty() || dialer.key == target.peer.key;
            // A dialer may hold the link of its device, which goes on. Any
            // other is stopped for a pause, and started anew to dial now.
            let stopped = target.paused || redial.contains(addr) || redial.contains(&target.owner);
            pinned && !dialer.task.is_finished() && !(stopped && active_peer_id(rt, &target.peer).is_none())
        });
        if !keep {
            dialer.abort();
        }
        keep
    });
    {
        let mut state = rt.state.lock().unwrap();
        state.mesh.peers.retain(|row| !revoked.contains(&row.fingerprint));
        state
            .mesh
            .address_owner
            .retain(|addr, _| wanted.contains_key(addr));
        for (addr, target) in &wanted {
            // The root goes by its registry. Elsewhere a device that has a
            // row goes by the name on it, which is that of its link while it
            // has one. The peer book has the name of an earlier link, or one
            // that another machine passed on.
            let name = registered
                .get(&target.fingerprint)
                .cloned()
                .or_else(|| row_name(&state.mesh.peers, &target.fingerprint))
                .unwrap_or_else(|| target.name.clone());
            if !target.configured && !target.fingerprint.is_empty() {
                // The peer book names the device at this address. A row that
                // held the bare address becomes one of that device's rows.
                state
                    .mesh
                    .address_owner
                    .insert(addr.clone(), target.fingerprint.clone());
                if let Some(row) = state
                    .mesh
                    .peers
                    .iter_mut()
                    .find(|p| p.address == *addr && p.fingerprint.is_empty() && !p.configured)
                {
                    row.fingerprint = target.fingerprint.clone();
                    row.name = name.clone();
                }
            }
            if !target.configured
                && !target.fingerprint.is_empty()
                && state.mesh.peers.iter().any(|p| {
                    p.fingerprint == target.fingerprint && p.state.starts_with("connected")
                })
            {
                continue;
            }
            // A dialer that already runs lists its address when it dials.
            if !dialers.contains_key(addr) && !state.mesh.peers.iter().any(|p| p.address == *addr) {
                state.mesh.peers.push(PeerLive {
                    address: addr.clone(),
                    pinned: !target.peer.key.is_empty(),
                    configured: target.configured,
                    fingerprint: target.fingerprint.clone(),
                    name,
                    state: "connecting".into(),
                    ..PeerLive::default()
                });
            }
        }
        state
            .mesh
            .peers
            .retain(|p| wanted.contains_key(&p.address) || p.state.starts_with("connected"));
    }
    for (addr, target) in wanted {
        if let std::collections::hash_map::Entry::Vacant(e) = dialers.entry(addr) {
            e.insert(Dialer::start(rt, local, target.peer, work));
        }
    }
}

async fn lan_discovery_loop(rt: Shared, local: Arc<LocalIdentity>) {
    let mut stop = rt.stop.subscribe();
    let sock = match super::net::bind_lan_udp() {
        Ok(sock) => {
            rt.state.lock().unwrap().mesh.lan_discovery = "active".into();
            sock
        }
        Err(error) => {
            rt.state.lock().unwrap().mesh.lan_discovery = format!("unavailable: {error}");
            return;
        }
    };
    let mesh_hex = fingerprint(local.root_spki());
    let dev_hex = fingerprint(local.device_spki());
    let mcast_dest = std::net::SocketAddr::from((
        super::net::LAN_DISCOVERY_GROUP,
        super::net::LAN_DISCOVERY_PORT,
    ));
    let bcast_dest = std::net::SocketAddr::from((
        std::net::Ipv4Addr::BROADCAST,
        super::net::LAN_DISCOVERY_PORT,
    ));
    let mut buf = [0u8; 512];
    loop {
        if *stop.borrow() {
            return;
        }
        let bound = rt.state.lock().unwrap().mesh.bound;
        for dest in [mcast_dest, bcast_dest] {
            // A machine that hears a beacon dials the address it came from:
            // a listener that does not take connections at every IPv4
            // address is announced only from an address it takes them at.
            let port = super::net::beacon_port(bound, || super::net::source_toward(dest));
            if let Some(beacon) =
                port.and_then(|port| super::net::encode_beacon(&mesh_hex, &dev_hex, port))
            {
                let _ = sock.send_to(&beacon, dest).await;
            }
        }
        let sleep = rt.clock.sleep("intercom-mesh-lan", Duration::from_secs(5));
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = stop.changed() => return,
                _ = &mut sleep => break,
                res = sock.recv_from(&mut buf) => {
                    if let Ok((n, src)) = res {
                        if let Some((peer_port, device)) = super::net::decode_beacon(&buf[..n], &mesh_hex, &dev_hex) {
                            let peer_addr = super::net::format_host_port(src.ip(), peer_port);
                            let state_dir = rt.cfg.state_dir.clone();
                            let now_ms = rt.clock.now_ms();
                            let peers_wake = rt.state.lock().unwrap().mesh.peers_wake.clone();
                            let _ = tokio::task::spawn_blocking(move || {
                                // A device that was revoked goes on announcing itself.
                                let revoked = registered(&state_dir.join("mesh")).revoked;
                                if device.len() == 16 && revoked.iter().any(|fp| fp.starts_with(&device)) {
                                    return;
                                }
                                let _ = super::peers::upsert_runtime_peer_addr(&state_dir, "", "", &peer_addr, "lan", now_ms);
                            }).await;
                            peers_wake.notify_one();
                        }
                    }
                }
            }
        }
    }
}

fn reset_aborted_links(rt: &Shared) {
    let mut state = rt.state.lock().unwrap();
    let live: Vec<(LinkId, u64)> = state
        .mesh
        .arbitration
        .values()
        .map(|row| (row.id, row.generation))
        .collect();
    for (id, generation) in live {
        settle_generation(&mut state, id, generation);
        state.links.clear_connection(id);
        if !state.retains_mesh_link(id) {
            state.links.remove(id);
        }
    }
    state.mesh.arbitration.clear();
    state.mesh.admitted_members.clear();
    state.mesh.pending_by_ip.clear(); // All inbound tasks have been joined.
    state.mesh.live_sockets = 0;
    restamp_mesh_labels(&mut state);
    state.mesh.mesh_links = state.links.mesh_count();
    links_ended(&mut state.mesh.peers, None);
    // Every dialer has been stopped: no dial is under way any more.
    for row in state
        .mesh
        .peers
        .iter_mut()
        .filter(|row| row.state == "connecting")
    {
        row.state = "disconnected".into();
    }
    state.mesh.wake.notify_waiters();
}

async fn listener_loop(
    rt: Shared,
    local: Arc<LocalIdentity>,
    listen: String,
    inbound: Arc<tokio::sync::Mutex<JoinSet<()>>>,
    work: Arc<MeshWork>,
) {
    let mut stop = rt.stop.subscribe();
    let slots = Arc::new(Semaphore::new(pre_admission_limit()));
    let mut delay = BACKOFF_MIN;
    loop {
        if *stop.borrow() {
            return;
        }
        match TcpListener::bind(&listen).await {
            Ok(listener) => {
                delay = BACKOFF_MIN;
                let local_addr = listener.local_addr().ok();
                let bound = local_addr
                    .map(|addr| addr.to_string())
                    .unwrap_or(listen.clone());
                {
                    let mut state = rt.state.lock().unwrap();
                    state.mesh.listener = format!("listening {bound}");
                    state.mesh.bound = super::net::bound(&listener);
                    state.mesh.listener_retry_at_ms = None;
                    // The links that were up before the listener was tell
                    // their peers of it now.
                    state.mesh.wake.notify_waiters();
                }
                loop {
                    if *stop.borrow() {
                        return;
                    }
                    let mut inbound = inbound.lock().await;
                    tokio::select! {
                        _ = stop.changed() => return,
                        _ = inbound.join_next(), if !inbound.is_empty() => {}
                        accepted = listener.accept() => {
                            match accepted {
                                Ok((tcp, peer_addr)) => {
                                    let _ = tcp.set_nodelay(true);
                                    let ip = peer_addr.ip();
                                    let Some(source) = SourceReservation::acquire(&rt, ip) else {
                                        log_refusal(&rt, &ip.to_string(), "per-source pre-admission cap; dropping connection");
                                        continue;
                                    };
                                    match slots.clone().try_acquire_owned() {
                                        Ok(permit) => {
                                            inbound.spawn(inbound_handshake(
                                                rt.clone(), local.clone(), tcp, source, permit, work.clone(),
                                            ));
                                        }
                                        Err(_) => {
                                            log_refusal(&rt, &ip.to_string(), "pre-admission cap; dropping connection");
                                        }
                                    }
                                }
                                Err(error) => {
                                    log_refusal(&rt, "accept", &format!("accept error: {error}"));
                                    let (wait, next) = engine::next_backoff(delay);
                                    delay = next;
                                    tokio::select! {
                                        _ = stop.changed() => return,
                                        _ = rt.clock.sleep("intercom-mesh-accept", wait) => {}
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Err(error) => {
                let (wait, next) = engine::next_backoff(delay);
                let retry_at = rt.clock.now_ms().saturating_add(wait.as_millis() as u64);
                let msg = format!(
                    "bind failed: {listen}: {error} (set messaging.mesh.listen or run 'pi-famulus config set mesh.listen host:port')"
                );
                mesh_log(&msg);
                {
                    let mut state = rt.state.lock().unwrap();
                    state.mesh.listener = msg;
                    state.mesh.listener_retry_at_ms = Some(retry_at);
                }
                delay = next;
                tokio::select! {
                    _ = stop.changed() => return,
                    _ = rt.clock.sleep("intercom-mesh-bind", wait) => {}
                }
            }
        }
    }
}

struct SourceReservation {
    rt: Shared,
    ip: IpAddr,
}

impl SourceReservation {
    fn acquire(rt: &Shared, ip: IpAddr) -> Option<Self> {
        Self::acquire_with_limit(rt, ip, per_source_limit())
    }

    fn acquire_with_limit(rt: &Shared, ip: IpAddr, limit: usize) -> Option<Self> {
        if limit == 0 {
            return None;
        }
        let mut state = rt.state.lock().unwrap();
        let held = state.mesh.pending_by_ip.entry(ip).or_insert(0);
        if *held >= limit {
            return None;
        }
        *held += 1;
        Some(Self { rt: rt.clone(), ip })
    }
}

impl Drop for SourceReservation {
    fn drop(&mut self) {
        let mut state = self
            .rt
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(held) = state.mesh.pending_by_ip.get_mut(&self.ip) {
            *held = held.saturating_sub(1);
            if *held == 0 {
                state.mesh.pending_by_ip.remove(&self.ip);
            }
        }
    }
}

fn local_device_spki(rt: &Shared) -> Option<Vec<u8>> {
    rt.state
        .lock()
        .unwrap()
        .mesh
        .live_identity
        .as_ref()
        .and_then(|slot| slot.read().ok().map(|local| local.device_spki().to_vec()))
}

async fn renew_self(rt: &Shared) {
    let dir = rt.cfg.state_dir.join("mesh");
    if !root_key_present(&dir) {
        return;
    }
    let Some(spki) = local_device_spki(rt) else {
        return;
    };
    let now = rt.clock.now_ms();
    let cred = tokio::task::spawn_blocking({
        let rt = rt.clone();
        let dir = dir.clone();
        let spki = spki.clone();
        move || {
            write_registry_under_gate(&rt, &dir, || {
                let mut root = RootAuthority::load(&dir)?;
                root.issue_for(&spki, now, DEFAULT_MEMBER_VALIDITY_MS)
            })
        }
    })
    .await;
    let Ok(Ok(credential)) = cred else {
        return;
    };
    let _ = store_issued(&dir, &fingerprint(&spki), credential.as_bytes());
    remember_issued(rt, &fingerprint(&spki), credential.as_bytes());
    handle_own_credential(
        rt,
        &json!({
            "type": "credential",
            "v": 1,
            "credential": base64_encode(credential.as_bytes())
        }),
    )
    .await;
}

fn current_local(rt: &Shared, fallback: &Arc<LocalIdentity>) -> Arc<LocalIdentity> {
    rt.state
        .lock()
        .unwrap()
        .mesh
        .live_identity
        .as_ref()
        .and_then(|slot| slot.read().ok().map(|guard| guard.clone()))
        .unwrap_or_else(|| fallback.clone())
}

fn write_registry_under_gate<T, E>(
    rt: &Shared,
    dir: &Path,
    write: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    let gate = rt.state.lock().unwrap().mesh.identity_gate.clone();
    let _gate = gate.lock().unwrap();
    let previous = rt.state.lock().unwrap().mesh.stamp.clone();
    let before = mesh_dir_stamp(dir);
    #[cfg(feature = "test-clock")]
    test_hold("PI_FAMULUS_MESH_HOLD_REGISTRY_WRITE");
    let value = write()?;
    let after = mesh_dir_stamp(dir);
    if before == previous && own_registry_write(&before, &after) {
        // The CLI uses a separate registry lock. If it revoked an active peer,
        // or a device on its way in, while we waited for that lock, don't
        // mask the change with our stamp.
        let peers = linked_devices(&rt.state.lock().unwrap());
        let registry = RootAuthority::load(dir);
        if registry.as_ref().is_ok_and(|root| {
            peers
                .iter()
                .all(|(_, spki)| matches!(root.is_revoked(spki), Ok(false)))
        }) {
            advance_own_stamp(rt, &previous, after, || mesh_dir_stamp(dir));
            // The stamp now covers whatever the CLI wrote while this write
            // waited for the registry lock, so the links are not opened
            // again for it. A revocation was ruled out above. A rename is
            // taken from the registry here, and the renewal round, which
            // issues the renamed device its credential, starts at once.
            if let Ok(root) = registry {
                let mut state = rt.state.lock().unwrap();
                let members = root.list();
                let renamed = name_devices_from_registry(&mut state, &members);
                if own_name_is_new(&mut state, &members) || renamed {
                    state.mesh.renew_wake.notify_one();
                }
            }
        }
    }
    Ok(value)
}

/// On the root, call every device what the registry calls it, on its link
/// and on its rows. The root names a device when it opens a link to it or
/// lists its addresses. A name that the registry gets afterwards is taken
/// from here, in each place where the root reads its registry and does not
/// open its links again. Returns whether a device that the root is linked to
/// or lists an address of went by another name.
fn name_devices_from_registry(state: &mut State, members: &[identity::MemberInfo]) -> bool {
    if !state.mesh.is_root {
        return false;
    }
    let mut renamed = false;
    for member in members {
        let fp = fingerprint(&member.spki);
        let name = shown_name(&fp, &member.name);
        renamed |= relabel(
            state,
            LinkId::Mesh(mesh_id(&member.spki)),
            &fp,
            name.clone(),
        );
        renamed |= name_rows(&mut state.mesh.peers, &fp, &name);
    }
    renamed
}

/// Whether the registry has a name for the root itself that it does not run
/// under, and for which no renewal round has been started. The root has no
/// link and no row to itself: it runs under the name in its credential, and
/// under a new one once it has installed the credential the round issues it.
/// It does not install one that expires no later than the one it has, as
/// when its clock is behind the moment that one was made. The names then
/// stay different, and every round writes the registry. So a name counts
/// once, and the round that comes once a minute tries it again.
fn own_name_is_new(state: &mut State, members: &[identity::MemberInfo]) -> bool {
    let own = state
        .mesh
        .live_identity
        .as_ref()
        .and_then(|slot| slot.read().ok().map(|local| local.clone()));
    let member = own.as_ref().and_then(|local| {
        members
            .iter()
            .find(|member| member.spki == local.device_spki())
    });
    let named = own
        .as_ref()
        .zip(member)
        .filter(|(local, member)| local.name() != member.name)
        .map(|(_, member)| member.name.clone());
    let new = state.mesh.is_root && named.is_some() && named != state.mesh.renewed_as;
    state.mesh.renewed_as = named;
    new
}

/// What the root's registry says of the other devices. Empty on any machine
/// that is not the root.
#[derive(Default)]
struct Registered {
    /// The name of each member, by fingerprint. The root lists the addresses
    /// of a member it has no link to under this name, not under the one in
    /// its peer book.
    names: HashMap<String, String>,
    /// The fingerprints of the revoked devices.
    revoked: HashSet<String>,
}

fn registered(dir: &Path) -> Registered {
    if !root_key_present(dir) {
        return Registered::default();
    }
    let Ok(root) = RootAuthority::load(dir) else {
        return Registered::default();
    };
    let named = root.list().into_iter().map(|member| {
        let fp = fingerprint(&member.spki);
        let name = shown_name(&fp, &member.name);
        (fp, name)
    });
    Registered { names: named.collect(), revoked: root.revoked_devices() }
}

fn write_membership_under_gate<T, E>(
    rt: &Shared,
    dir: &Path,
    write: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    let gate = rt.state.lock().unwrap().mesh.identity_gate.clone();
    let _gate = gate.lock().unwrap();
    let previous = rt.state.lock().unwrap().mesh.stamp.clone();
    // A CLI write can land before, during or just after installation.
    // Compare membership and root key at all three reads, but never mark
    // that registry as seen: take_registry_change must check revocations.
    let stamp = || mesh_dir_stamp(dir).with_registry_from(&previous);
    let before = stamp();
    let value = write()?;
    let after = stamp();
    if before == previous && own_membership_write(&before, &after) {
        advance_own_stamp(rt, &previous, after, stamp);
    }
    Ok(value)
}

fn advance_own_stamp(
    rt: &Shared,
    previous: &MeshStamp,
    after: MeshStamp,
    current: impl FnOnce() -> MeshStamp,
) {
    let mut state = rt.state.lock().unwrap();
    if state.mesh.stamp == *previous && current() == after {
        state.mesh.stamp = after;
    }
}

/// The root's renewal round: once a minute, and at once when the root has
/// taken a registry that another process wrote.
async fn renew_loop(rt: Shared) {
    let mut stop = rt.stop.subscribe();
    let wake = rt.state.lock().unwrap().mesh.renew_wake.clone();
    state_root_device(&rt).await;
    loop {
        if *stop.borrow() {
            return;
        }
        tokio::select! {
            _ = stop.changed() => return,
            _ = wake.notified() => {}
            _ = rt.clock.sleep("intercom-mesh-renew", Duration::from_secs(60)) => {}
        }
        tick_renewal(&rt).await;
        state_root_device(&rt).await;
    }
}

/// On the root, state that this device is the root, unless the newest
/// statement held says so and is not due for renewal. The new one is issued
/// later than the one it replaces, also when the machine that was the root
/// before has a clock that is ahead.
async fn state_root_device(rt: &Shared) {
    let dir = rt.cfg.state_dir.join("mesh");
    if !root_key_present(&dir) {
        return;
    }
    let Some(own_spki) = local_device_spki(rt) else {
        return;
    };
    let now = rt.clock.now_ms();
    let signed = tokio::task::spawn_blocking({
        let rt = rt.clone();
        move || {
            let root = RootAuthority::load(&dir).ok()?;
            let held = rt.state.lock().unwrap().mesh.stated_root(root.root_spki(), now);
            let own_fp = fingerprint(&own_spki);
            if held.as_ref().is_some_and(|held| held.device_fp == own_fp && !held.renewal_due(now)) {
                return None;
            }
            let issued_at = held.map_or(now, |held| now.max(held.issued_at.saturating_add(1)));
            root.sign_root_device(&own_spki, issued_at, DEFAULT_MEMBER_VALIDITY_MS).ok()
        }
    })
    .await;
    if let Ok(Some(signed)) = signed {
        keep_root_device(rt, signed);
    }
}

/// Keep a statement about the root's device if it is valid and newer than
/// the one held, and tell every linked device. A device it is not news to
/// does not pass it on again.
fn keep_root_device(rt: &Shared, signed: Vec<u8>) {
    let now = rt.clock.now_ms();
    let mut state = rt.state.lock().unwrap();
    let Some(root_spki) = state
        .mesh
        .live_identity
        .as_ref()
        .and_then(|slot| slot.read().ok().map(|local| local.root_spki().to_vec()))
    else {
        return;
    };
    let Ok(stated) = identity::verify_root_device(&root_spki, &signed, now) else {
        return;
    };
    let held = state.mesh.stated_root(&root_spki, now);
    if held.is_some_and(|held| held.issued_at >= stated.issued_at) {
        return;
    }
    let frame = json!({
        "type": "mesh_endpoints",
        "v": 1,
        "root_device": base64_encode(&signed),
    });
    state.mesh.root_device = Some(signed);
    state.links.try_send_all_mesh(frame);
}

async fn tick_renewal(rt: &Shared) {
    let dir = rt.cfg.state_dir.join("mesh");
    if !root_key_present(&dir) {
        return;
    }
    let now = rt.clock.now_ms();
    let members = tokio::task::spawn_blocking({
        let dir = dir.clone();
        move || RootAuthority::load(&dir).map(|root| root.list())
    })
    .await;
    let Ok(Ok(members)) = members else {
        return;
    };
    let issued = load_issued(&dir);
    let renamed_self = {
        let mut state = rt.state.lock().unwrap();
        name_devices_from_registry(&mut state, &members);
        // This is the round for the name the root has there now.
        own_name_is_new(&mut state, &members);
        state.mesh.renewed_as.is_some()
    };
    let own_spki = local_device_spki(rt);
    let mut changed = false;
    for member in members {
        let fp = fingerprint(&member.spki);
        let due = match issued.get(&fp) {
            // A renamed device is due at once: its credential still names it
            // as before.
            Some(bytes) => {
                renewal_due(bytes, now).unwrap_or(true)
                    || identity::issued_member_name(bytes).as_deref() != Some(member.name.as_str())
            }
            None => true,
        };
        // The one on record for the root itself may name it as the registry
        // does and be one it could not install.
        let due = due || (renamed_self && own_spki.as_ref() == Some(&member.spki));
        if !due {
            continue;
        }
        let cred = tokio::task::spawn_blocking({
            let rt = rt.clone();
            let dir = dir.clone();
            let spki = member.spki.clone();
            move || {
                write_registry_under_gate(&rt, &dir, || {
                    let mut root = RootAuthority::load(&dir)?;
                    root.issue_for(&spki, now, DEFAULT_MEMBER_VALIDITY_MS)
                })
            }
        })
        .await;
        let Ok(Ok(credential)) = cred else {
            continue;
        };
        let _ = store_issued(&dir, &fp, credential.as_bytes());
        remember_issued(rt, &fp, credential.as_bytes());
        if local_device_spki(rt).as_deref() == Some(member.spki.as_slice()) {
            handle_own_credential(
                rt,
                &json!({
                    "type": "credential",
                    "v": 1,
                    "credential": base64_encode(credential.as_bytes())
                }),
            )
            .await;
        } else {
            push_credential_if_connected(rt, &member.spki, credential.as_bytes());
        }
        changed = true;
    }
    if changed {
        broadcast_bundle(rt);
    }
}

fn push_credential_if_connected(rt: &Shared, spki: &[u8], presented: &[u8]) {
    let id = LinkId::Mesh(mesh_id(spki));
    let frame = json!({
        "type": "credential",
        "v": 1,
        "credential": base64_encode(presented)
    });
    let state = rt.state.lock().unwrap();
    if let Some(writer) = state
        .links
        .try_get(id)
        .and_then(|link| link.connection.writer.as_ref())
    {
        let _ = writer.try_send(crate::intercom::Push {
            value: frame,
            written: None,
            fence: None,
        });
    }
}

fn remember_issued(rt: &Shared, fingerprint: &str, presented: &[u8]) {
    let mut state = rt.state.lock().unwrap();
    let bundle = &mut state.mesh.bundle;
    if bundle.get(fingerprint).is_some_and(|old| {
        identity::issued_member_expiry(old)
            .zip(identity::issued_member_expiry(presented))
            .is_some_and(|(old, new)| old >= new)
    }) {
        return;
    }
    bundle.insert(fingerprint.to_string(), presented.to_vec());
}

fn purge_revoked_bundle(rt: &Shared) {
    let dir = rt.cfg.state_dir.join("mesh");
    if !root_key_present(&dir) {
        return;
    }
    let Ok(root) = RootAuthority::load(&dir) else {
        return;
    };
    let now = rt.clock.now_ms();
    let root_spki = root.root_spki().to_vec();
    let bundle = rt.state.lock().unwrap().mesh.bundle.clone();
    let drop: Vec<String> = bundle
        .iter()
        .filter_map(|(fp, bytes)| {
            let Ok(verified) = identity::verify_member_anywhere(&root_spki, bytes, now) else {
                return Some(fp.clone());
            };
            match root.is_revoked(&verified.spki) {
                Ok(true) | Err(_) => Some(fp.clone()),
                Ok(false) => None,
            }
        })
        .collect();
    if drop.is_empty() {
        return;
    }
    let mut state = rt.state.lock().unwrap();
    for fp in drop {
        state.mesh.bundle.remove(&fp);
    }
}

fn broadcast_bundle(rt: &Shared) {
    purge_revoked_bundle(rt);
    let credentials: Vec<String> = {
        let state = rt.state.lock().unwrap();
        if state.mesh.bundle.is_empty() {
            return;
        }
        if state.mesh.bundle.len() > 256 {
            mesh_log("credential bundle exceeds 256 entries; dropping extras");
        }
        state
            .mesh
            .bundle
            .values()
            .take(256)
            .map(|bytes| base64_encode(bytes))
            .collect()
    };
    let frame = json!({
        "type": "credential_bundle",
        "v": 1,
        "credentials": credentials
    });
    if frame.to_string().len() > MAX_FRAME {
        mesh_log("credential bundle exceeds 1 MiB; dropping");
        return;
    }
    rt.state.lock().unwrap().links.try_send_all_mesh(frame);
}

async fn inbound_handshake(
    rt: Shared,
    local: Arc<LocalIdentity>,
    tcp: TcpStream,
    source: SourceReservation,
    permit: tokio::sync::OwnedSemaphorePermit,
    work: Arc<MeshWork>,
) {
    let ip = source.ip;
    let local_ip = tcp.local_addr().ok().map(|addr| addr.ip());
    if local_expired(&rt) {
        renew_self(&rt).await;
    }
    let local = current_local(&rt, &local);
    if !wait_client_hello(&rt, &tcp).await {
        log_refusal(&rt, &ip.to_string(), "first-byte deadline");
        drop(permit);
        return;
    }
    {
        let mut state = rt.state.lock().unwrap();
        state.mesh.handshakes = state.mesh.handshakes.saturating_add(1);
    }
    let now = rt.clock.now_ms();
    let established = accept_wire2(tcp, local.clone(), now).await;
    drop(permit);
    drop(source);
    match established {
        Ok(established) => {
            if !rt.state.lock().unwrap().mesh.is_root && local_expired(&rt) {
                receive_renewal_credential(&rt, established.stream).await;
                return;
            }
            admit(
                &rt,
                &local,
                established,
                None,
                Some(ip),
                local_ip,
                true,
                &work,
            )
            .await;
        }
        Err(error) => {
            log_refusal(
                &rt,
                &ip.to_string(),
                &format!("inbound handshake: {error:?}"),
            );
        }
    }
}

async fn wait_client_hello(rt: &Shared, tcp: &TcpStream) -> bool {
    let mut buf = [0u8; 1];
    let mut stop = rt.stop.subscribe();
    tokio::select! {
        _ = stop.changed() => false,
        _ = rt.clock.sleep("intercom-mesh-clienthello", Duration::from_millis(first_byte_ms())) => false,
        result = tcp.peek(&mut buf) => result.ok().is_some_and(|n| n > 0),
    }
}

fn active_peer_id(rt: &Shared, peer: &MeshPeer) -> Option<[u8; 32]> {
    let state = rt.state.lock().unwrap();
    let fp = if !peer.key.is_empty() {
        peer.key.as_str()
    } else {
        state
            .mesh
            .peers
            .iter()
            .find(|p| p.address == peer.address && !p.fingerprint.is_empty())
            .map(|p| p.fingerprint.as_str())
            .or_else(|| {
                state
                    .mesh
                    .address_owner
                    .get(&peer.address)
                    .map(String::as_str)
            })
            .unwrap_or("")
    };
    if fp.is_empty() {
        return None;
    }
    state.mesh.arbitration.iter().find_map(|(peer_id, row)| {
        state
            .links
            .try_get(row.id)
            .filter(|link| link.mesh_fingerprint == fp)
            .map(|_| *peer_id)
    })
}

async fn dialer_loop(rt: Shared, local: Arc<LocalIdentity>, peer: MeshPeer, work: Arc<MeshWork>) {
    let mut stop = rt.stop.subscribe();
    let mut delay = BACKOFF_MIN;
    loop {
        if *stop.borrow() {
            return;
        }
        // Another dialer starts when it is resumed.
        if rt.state.lock().unwrap().mesh.paused.contains(&peer.address) {
            return;
        }
        if let Some(peer_id) = active_peer_id(&rt, &peer) {
            // The device is linked through another address. This one is not
            // dialled until that link ends, and its row says so.
            stand_by(&rt, &peer.address, peer_id);
            wait_before_redial(&rt, &mut stop, peer_id, &mut delay).await;
            continue;
        }
        if local_expired(&rt) {
            delay = BACKOFF_MIN;
            set_peer(&rt, &peer.address, |row| {
                row.reason = "credential expired, waiting for the root machine".into();
            });
        }
        ensure_row(&rt, &peer);
        dialling(&rt, &peer.address);
        let outcome = dial_once(&rt, current_local(&rt, &local), &peer, &work).await;
        match outcome {
            DialOutcome::Up { lived_ms, peer_id } => {
                if lived_ms >= HEALTHY_SESSION_MS {
                    delay = BACKOFF_MIN;
                }
                wait_before_redial(&rt, &mut stop, peer_id, &mut delay).await;
            }
            DialOutcome::Lost { peer_id, reason } => {
                // The peer answered and no link was kept. The row says why,
                // and when the address is dialled again, unless it shows the
                // link the device already has.
                let retry_at = rt
                    .clock
                    .now_ms()
                    .saturating_add(delay.max(BACKOFF_MIN).as_millis() as u64);
                set_peer(&rt, &peer.address, |row| {
                    if row.state == "connecting" {
                        row.state = "backoff".into();
                        row.reason = reason;
                        row.retry_at_ms = Some(retry_at);
                    }
                });
                wait_before_redial(&rt, &mut stop, peer_id, &mut delay).await;
            }
            DialOutcome::Renewed => {
                delay = BACKOFF_MIN;
            }
            DialOutcome::SelfConnection => {
                mesh_log("self-connection; not retrying this peer until restart");
                set_peer(&rt, &peer.address, |row| {
                    if row.state.starts_with("connected") {
                        return;
                    }
                    row.state = "self".into();
                    row.reason = "self-connection".into();
                    row.rtt_ms = None;
                });
                let _ = stop.changed().await;
                return;
            }
            DialOutcome::NoPin => {
                // The dialer keeps the key it was started with, so no later
                // dial does better. It stops here, as it does after reaching
                // this machine itself, and the row goes on saying why.
                mesh_log(&format!("{}: {KEY_GIVES_NO_PIN}", peer.address));
                set_peer(&rt, &peer.address, |row| {
                    row.state = "backoff".into();
                    row.reason = KEY_GIVES_NO_PIN.into();
                    row.retry_at_ms = None;
                    row.rtt_ms = None;
                });
                let _ = stop.changed().await;
                return;
            }
            DialOutcome::Failed(reason) => {
                mesh_log(&format!("{}: {reason}", peer.address));
                let (wait, next) = engine::next_backoff(delay);
                let retry_at = rt.clock.now_ms().saturating_add(wait.as_millis() as u64);
                dial_failed(&rt, &peer.address, reason, retry_at);
                delay = next;
                let (wake, epoch) = {
                    let state = rt.state.lock().unwrap();
                    (state.mesh.wake.clone(), state.mesh.reconnect_epoch)
                };
                if rt.state.lock().unwrap().mesh.reconnect_epoch != epoch {
                    delay = BACKOFF_MIN;
                    continue;
                }
                tokio::select! {
                    _ = stop.changed() => return,
                    _ = wake.notified() => {
                        if active_peer_id(&rt, &peer).is_none() {
                            delay = BACKOFF_MIN;
                        }
                    }
                    _ = rt.clock.sleep("intercom-mesh-dial", wait) => {}
                }
            }
        }
    }
}

async fn wait_before_redial(
    rt: &Shared,
    stop: &mut tokio::sync::watch::Receiver<bool>,
    peer_id: [u8; 32],
    delay: &mut Duration,
) {
    let up_since = rt.clock.now_ms();
    let wake = rt.state.lock().unwrap().mesh.wake.clone();
    let mut was_up = false;
    while winner_up(rt, peer_id) {
        was_up = true;
        tokio::select! {
            _ = stop.changed() => return,
            _ = wake.notified() => {}
            _ = rt.clock.sleep("intercom-mesh-dial", BACKOFF_MIN) => {}
        }
        if *stop.borrow() {
            return;
        }
    }
    if was_up && rt.clock.now_ms().saturating_sub(up_since) >= HEALTHY_SESSION_MS {
        *delay = BACKOFF_MIN;
    }
    let wait = (*delay).max(BACKOFF_MIN);
    let retry_at = rt.clock.now_ms().saturating_add(wait.as_millis() as u64);
    let wake = rt.state.lock().unwrap().mesh.wake.clone();
    tokio::select! {
        _ = stop.changed() => {},
        _ = wake.notified() => {},
        _ = rt.clock.sleep("intercom-mesh-dial", wait) => {}
    }
    let _ = retry_at;
}

fn winner_up(rt: &Shared, peer_id: [u8; 32]) -> bool {
    rt.state
        .lock()
        .unwrap()
        .mesh
        .arbitration
        .contains_key(&peer_id)
}

fn local_expired(rt: &Shared) -> bool {
    let state = rt.state.lock().unwrap();
    let Some(not_after) = state.mesh.local_not_after else {
        return false;
    };
    rt.clock.now_ms() >= not_after.saturating_add(SKEW_MS)
}

enum DialOutcome {
    Up {
        lived_ms: u64,
        peer_id: [u8; 32],
    },
    /// The peer answered and no link was kept, for `reason`.
    Lost {
        peer_id: [u8; 32],
        reason: String,
    },
    Renewed,
    SelfConnection,
    /// The key of the address gives no pin, and nothing was connected.
    NoPin,
    Failed(String),
}

async fn dial_once(
    rt: &Shared,
    local: Arc<LocalIdentity>,
    peer: &MeshPeer,
    work: &MeshWork,
) -> DialOutcome {
    // Before anything is connected: an address whose key gives no pin is
    // not dialled as one that has no key.
    let Ok(expected) = pin_bytes(&peer.key) else {
        return DialOutcome::NoPin;
    };
    let connect = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(&peer.address)).await;
    let tcp = match connect {
        Ok(Ok(tcp)) => {
            let _ = tcp.set_nodelay(true);
            tcp
        }
        Ok(Err(error)) => return DialOutcome::Failed(error.to_string()),
        Err(_) => return DialOutcome::Failed("connect timed out".into()),
    };
    {
        let mut state = rt.state.lock().unwrap();
        state.mesh.handshakes = state.mesh.handshakes.saturating_add(1);
    }
    if local_expired(rt) {
        renew_self(rt).await;
    }
    let local = current_local(rt, &local);
    let now = rt.clock.now_ms();
    let remote_ip = tcp.peer_addr().ok().map(|addr| addr.ip());
    let local_ip = tcp.local_addr().ok().map(|addr| addr.ip());
    let connect_result = dial_wire2(tcp, local.clone(), expected, now).await;
    match connect_result {
        Ok(established) => {
            let peer_id = mesh_id(&established.admitted.peer_spki);
            if !rt.state.lock().unwrap().mesh.is_root && local_expired(rt) {
                receive_renewal_credential(rt, established.stream).await;
                if !local_expired(rt) {
                    return DialOutcome::Renewed;
                }
                let reason = "this device's credential has expired and the peer could not renew it; connect to the root machine";
                return DialOutcome::Lost {
                    peer_id,
                    reason: reason.into(),
                };
            }
            match admit(
                rt,
                &local,
                established,
                Some(peer.address.clone()),
                remote_ip,
                local_ip,
                false,
                work,
            )
            .await
            {
                AdmitEnd::Kept { lived_ms } => DialOutcome::Up { lived_ms, peer_id },
                AdmitEnd::Lost(reason) => DialOutcome::Lost {
                    peer_id,
                    reason: reason.into(),
                },
            }
        }
        Err(HandshakeError::SelfConnection) => DialOutcome::SelfConnection,
        Err(error) => DialOutcome::Failed(format!("{error:?}")),
    }
}

/// Why an address is not dialled when its key gives no pin, in words for its
/// row. The configuration refuses such a key, so it is the peer book that
/// holds it, and a daemon that runs does not take up a correction made there.
const KEY_GIVES_NO_PIN: &str =
    "its key in mesh-peers.json is neither a device fingerprint nor a public key, so \
     it is not dialled; forget the address with `pi-famulus mesh peers rm <address>`";

/// What a dial of an address with `key` is pinned to: the fingerprint or the
/// public key of a device, and nothing for an address without a key. A key
/// that is neither is an error, and not an address without a key: a dial
/// without a pin takes whichever device of the mesh answers. The
/// configuration refuses such a key, and a dial does not rely on that.
fn pin_bytes(key: &str) -> Result<Option<Vec<u8>>, ()> {
    if key.is_empty() {
        return Ok(None);
    }
    let bytes = decode_hex(key)?;
    if identity::raw_from_spki(&bytes).is_some() || bytes.len() == 32 {
        Ok(Some(bytes))
    } else {
        Err(())
    }
}

fn decode_hex(text: &str) -> Result<Vec<u8>, ()> {
    if text.is_empty() || !text.len().is_multiple_of(2) || !text.is_ascii() {
        return Err(());
    }
    if !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(());
    }
    let text = text.to_ascii_lowercase();
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).map_err(|_| ()))
        .collect()
}

enum AdmitEnd {
    Kept {
        lived_ms: u64,
    },
    /// No link was kept; why, in words for the row of a dialled address.
    Lost(std::borrow::Cow<'static, str>),
}

#[allow(clippy::too_many_arguments)]
async fn admit(
    rt: &Shared,
    local: &Arc<LocalIdentity>,
    established: super::handshake::Established,
    configured_address: Option<String>,
    remote_ip: Option<IpAddr>,
    local_ip: Option<IpAddr>,
    inbound: bool,
    work: &MeshWork,
) -> AdmitEnd {
    wait_admit_gate().await;
    let admitted = established.admitted;
    let mut stream = established.stream;
    if *rt.stop.subscribe().borrow() {
        close_replaced(&mut stream).await;
        return AdmitEnd::Lost("the daemon is stopping".into());
    }
    if admitted.renewal_only {
        if let Some(address) = configured_address {
            // No link comes of this dial, but it did authenticate the device
            // at the address. Record it on the peer row, as an admitted or a
            // rejected dial does: the member dials back as soon as it holds
            // the renewal, and a dialer that cannot tell it is the device it
            // has just served dials the address again. That duplicate goes to
            // the tie-break, which may replace the link already in use.
            let fp = fingerprint(&admitted.peer_spki);
            // The root goes by its registry here as well. A device that was
            // renamed while it was away presents its former name, and the
            // renewal it is about to be sent carries the new one.
            let is_root = rt.state.lock().unwrap().mesh.is_root;
            let registered = if is_root {
                registry_name(local, &admitted.peer_spki).await
            } else {
                None
            };
            let name = shown_name(&fp, registered.as_deref().unwrap_or(&admitted.peer_name));
            let mut state = rt.state.lock().unwrap();
            let live = state
                .mesh
                .arbitration
                .get(&mesh_id(&admitted.peer_spki))
                .map(|row| {
                    if row.direction == Direction::Inbound {
                        "connected-inbound"
                    } else {
                        "connected-outbound"
                    }
                });
            let name = match registered {
                Some(_) => name,
                None => linked_name(&state.mesh, &fp).unwrap_or(name),
            };
            attach_status(&mut state.mesh, Some(address), fp, name, false, live, None);
        }
        let reason = match send_renewal_credential(rt, local, &admitted, &mut stream).await {
            Ok(()) => {
                "its credential had expired and was renewed over this dial; it has to connect again"
                    .into()
            }
            Err(cause) => {
                format!("its credential has expired and could not be renewed: {cause}").into()
            }
        };
        return AdmitEnd::Lost(reason);
    }
    // The device is on its way in from here on, before the registry is asked
    // about it: a revocation the root takes from now on reaches it.
    let (arrival, is_root) = Arrival::begin(rt, &admitted.peer_spki);
    // The handshake authenticates the credential, but the registry is the
    // authority on revocation and invitation redemption. No link or writer may
    // become visible until the root has authorized this specific presentation.
    let first_member = if is_root {
        match authorize_at_root(rt, local, &admitted).await {
            Ok(first_member) => first_member,
            Err(error) => {
                // The device is told nothing, and one that joined with an
                // invite has reported success by now: this line is where the
                // reason can be found.
                let refused = fingerprint(&admitted.peer_spki);
                mesh_log(&format!(
                    "root refused mesh admission of {refused}: {error}"
                ));
                close_replaced(&mut stream).await;
                return AdmitEnd::Lost(format!("refused by this root: {error}").into());
            }
        }
    } else {
        None
    };
    if admitted.wire2 {
        let settings = Message::Binary(crate::wire::settings().into());
        if !matches!(
            tokio::time::timeout(WRITE_TIMEOUT, stream.send(settings)).await,
            Ok(Ok(()))
        ) {
            return AdmitEnd::Lost("it did not take the first frame of the link".into());
        }
    }
    #[cfg(feature = "test-clock")]
    let _ = tokio::task::spawn_blocking(|| test_hold("PI_FAMULUS_MESH_HOLD_ADMISSION")).await;
    // The root is the authority on names: it goes by its registry, not by a
    // credential. It reads the name here and not further down: once a device
    // that joins has been sent its credential, nothing is waited for until
    // its link is up.
    let registered = if is_root {
        registry_name(local, &admitted.peer_spki).await
    } else {
        None
    };
    let own_first = rt.state.lock().unwrap().mesh.local_kind.as_deref() == Some("first");
    let mut not_after = admitted.credential_not_after;
    if let Some(credential) = &first_member {
        // Redemption retries may return the original credential, not a fresh
        // seven-day lease. Use its signed bounds, never the invite or now().
        let Ok(member) = identity::verify(
            local.root_spki(),
            Some(credential.as_bytes()),
            &admitted.peer_spki,
            rt.clock.now_ms(),
        ) else {
            close_replaced(&mut stream).await;
            return AdmitEnd::Lost(
                "the member credential issued for it could not be verified".into(),
            );
        };
        if member.kind != CredentialKind::Member {
            close_replaced(&mut stream).await;
            return AdmitEnd::Lost(
                "the member credential issued for it could not be verified".into(),
            );
        }
        not_after = member.not_after;
        // Send the upgrade on the exact socket that redeemed the invite,
        // before either side makes an arbitration winner routable.
        let frame = json!({
            "type": "credential",
            "v": 1,
            "credential": base64_encode(credential.as_bytes())
        });
        let Some(message) = on_wire(admitted.wire2, Message::Text(frame.to_string().into()))
        else {
            return AdmitEnd::Lost("its member credential could not be encoded".into());
        };
        if !matches!(
            tokio::time::timeout(WRITE_TIMEOUT, stream.send(message)).await,
            Ok(Ok(()))
        ) {
            return AdmitEnd::Lost("it did not take its member credential in time".into());
        }
    }
    let initial_frame = if !is_root && own_first && admitted.kind == CredentialKind::Member {
        // On a v2 link the peer's Settings come ahead of it.
        let first = async {
            loop {
                match stream.next().await {
                    Some(Ok(message)) if admitted.wire2 && is_settings(&message) => {}
                    other => break other,
                }
            }
        };
        match tokio::time::timeout(WRITE_TIMEOUT, first).await {
            Ok(Some(Ok(Message::Close(_)))) | Ok(Some(Err(_))) | Ok(None) => {
                return AdmitEnd::Lost(
                    "it closed the link before this device had its member credential".into(),
                );
            }
            Ok(Some(Ok(message))) => {
                // A credential is small: it is one message, never chunks.
                let frame = match &message {
                    Message::Binary(bytes) if admitted.wire2 => {
                        crate::wire::direct::DirectReader::default()
                            .read(bytes)
                            .ok()
                            .flatten()
                    }
                    Message::Text(text) if !admitted.wire2 => {
                        serde_json::from_str::<Value>(text).ok()
                    }
                    _ => None,
                };
                match frame.filter(|frame| str_field(frame, "type") == "credential") {
                    Some(frame) => {
                        handle_own_credential(rt, &frame).await;
                        None
                    }
                    None => Some(Ok(message)),
                }
            }
            Err(_) => None,
        }
    } else {
        None
    };
    let peer_spki = admitted.peer_spki.clone();
    let peer_id = mesh_id(&peer_spki);
    let id = LinkId::Mesh(peer_id);
    let fp = fingerprint(&peer_spki);
    let direction = admitted.direction;
    let pinned = pinned_by_configuration(
        rt.cfg
            .mesh
            .as_ref()
            .map_or(&[], |mesh| mesh.peers.as_slice()),
        configured_address.as_deref(),
        &fingerprint(local.device_spki()),
        &peer_spki,
    );
    let mut reject = false;
    let pushes = pushes();
    let listed = 'listed: {
        let mut state = rt.state.lock().unwrap();
        // The registry has revoked the device since it was asked about it,
        // or this machine has become the root and its registry revokes it.
        // Its link does not show. From here on the device is a linked one,
        // and a revocation ends its link.
        if arrival.revoked(&mut state) {
            break 'listed None;
        }
        // The device is named under the lock that makes its link visible. A
        // credential that a bundle brought before this is found here, and
        // one that a bundle brings afterwards relabels the link.
        let name = match &registered {
            Some(name) => shown_name(&fp, name),
            None => newest_name(&state.mesh, &fp, &admitted.peer_name, not_after),
        };
        let now = rt.clock.now_ms();
        if let Some(existing) = state.mesh.arbitration.get(&peer_id).cloned() {
            if existing.direction != direction {
                if keep(
                    local.device_spki(),
                    &peer_spki,
                    existing.direction,
                    direction,
                ) == Keep::First
                {
                    reject = true;
                } else {
                    supersede(&mut state, existing.id);
                }
            } else if inbound {
                reject = false;
                supersede(&mut state, existing.id);
            } else {
                supersede(&mut state, existing.id);
            }
        }
        if let Some(address) = &configured_address {
            claim_configured_address(&mut state, id, address.clone());
        }
        Some(if reject {
            let live = state.mesh.arbitration.get(&peer_id).map(|row| {
                if row.direction == Direction::Inbound {
                    "connected-inbound"
                } else {
                    "connected-outbound"
                }
            });
            let shown = linked_name(&state.mesh, &fp).unwrap_or_else(|| name.clone());
            attach_status(
                &mut state.mesh,
                configured_address.clone(),
                fp.clone(),
                shown,
                pinned,
                live,
                None,
            );
            // The connection in use stays. The peer may have admitted this
            // one first and written to it, so read it until it closes. One
            // connection is read besides the one in use, so a replaced one
            // that is still read ends here, and a request still open on it
            // reports `unknown`. Closing this dial unread instead would drop
            // a notice the peer has already written to it, and unlike the
            // request, nobody would learn of that.
            let generation = state.mesh.allocate_generation();
            if let Some(link) = state.links.try_get_mut(id) {
                link.connection.drain(generation);
            }
            state.mesh.wake.notify_waiters();
            generation
        } else {
            let generation = state.mesh.allocate_generation();
            {
                let link = state.links.insert(id);
                link.connection.generation = generation;
                link.connection.peer_not_after = not_after;
                link.connection.mesh_root = fingerprint(local.root_spki());
                link.mesh_raw_name = sanitise_label(&name);
                link.mesh_fingerprint = fp.clone();
                link.mesh_peer_spki = peer_spki.clone();
                // The link takes what is pushed to it from the step that
                // shows it. Its session starts right after this step, and
                // another thread can ask for the machine before it has: that
                // request waits in the channel for the session. A link with
                // controls left from an earlier connection takes pushes once
                // its session has written those.
                if link.control_outbox.is_empty() {
                    link.connection.writer = Some(pushes.0.clone());
                }
            }
            restamp_mesh_labels(&mut state);
            state.mesh.arbitration.insert(
                peer_id,
                Arbitration {
                    generation,
                    direction,
                    started_ms: now,
                    id,
                },
            );
            if admitted.kind == CredentialKind::Member || first_member.is_some() {
                state.mesh.admitted_members.insert(peer_id);
            } else {
                state.mesh.admitted_members.remove(&peer_id);
            }
            state.mesh.live_sockets = state.mesh.live_sockets.saturating_add(1);
            state.mesh.mesh_links = state.links.mesh_count();
            state.mesh.wake.notify_waiters();
            attach_status(
                &mut state.mesh,
                configured_address.clone(),
                fp.clone(),
                name.clone(),
                pinned,
                Some(if inbound {
                    "connected-inbound"
                } else {
                    "connected-outbound"
                }),
                Some(&admitted.tls_kx),
            );
            generation
        })
    };
    if listed.is_some() && !reject {
        let mut state = rt.state.lock().unwrap();
        for peer in state.mesh.peers.iter_mut().filter(|peer| peer.fingerprint == fp) {
            peer.wire = Some(if admitted.wire2 { 2 } else { 1 });
        }
    }
    drop(arrival);
    let Some(generation) = listed else {
        let error = identity::IdentityError::Revoked;
        mesh_log(&format!("root refused mesh admission of {fp}: {error}"));
        close_replaced(&mut stream).await;
        return AdmitEnd::Lost(format!("refused by this root: {error}").into());
    };
    // The session starts next, with nothing waited for in between.
    let mut end = SessionEnd {
        rt: rt.clone(),
        id,
        peer_id,
        fp: fp.clone(),
        generation,
        ended: false,
    };
    #[cfg(feature = "test-clock")]
    if std::env::var_os("PI_FAMULUS_MESH_HOLD_SESSION").is_some() {
        let _ = tokio::task::spawn_blocking(|| test_hold("PI_FAMULUS_MESH_HOLD_SESSION")).await;
    }
    let started = rt.clock.now_ms();
    session(
        rt.clone(),
        id,
        stream,
        peer_id,
        fp,
        generation,
        local.clone(),
        admitted,
        first_member.is_some(),
        configured_address,
        remote_ip,
        local_ip,
        work,
        pushes,
        initial_frame,
    )
    .await;
    end.ended = true;
    if reject {
        return AdmitEnd::Lost("the device is already linked".into());
    }
    let lived_ms = rt.clock.now_ms().saturating_sub(started);
    AdmitEnd::Kept { lived_ms }
}

/// Whether the configuration pins the device of a link: by the key of the
/// entry for the address that was dialled, or else by the key of any entry
/// that names the device. An entry whose key is this machine's own is left
/// out when the addresses to dial are put together. It is not what its
/// address was dialled for, and pins nothing.
fn pinned_by_configuration(
    peers: &[MeshPeer],
    dialled: Option<&str>,
    own_fp: &str,
    peer_spki: &[u8],
) -> bool {
    let own = |peer: &MeshPeer| super::peers::device_fingerprint(&peer.key) == own_fp;
    match dialled.and_then(|address| {
        peers
            .iter()
            .find(|peer| peer.address == address && !own(peer))
    }) {
        Some(entry) => !entry.key.is_empty(),
        None => peers.iter().any(
            |peer| matches!(pin_bytes(&peer.key), Ok(Some(key)) if pinned_equals(&key, peer_spki)),
        ),
    }
}

/// Ends the session of a connection whose task is dropped before the
/// session has ended by itself. The mesh loop stops the dialer of an
/// address that is no longer one to dial, and the connection that dialer
/// made is closed with it. The link would otherwise stay listed as up with
/// nothing reading or writing it, and a request written to it would have
/// its 15 seconds to wait.
struct SessionEnd {
    rt: Shared,
    id: LinkId,
    peer_id: [u8; 32],
    fp: String,
    generation: u64,
    ended: bool,
}

impl Drop for SessionEnd {
    fn drop(&mut self) {
        if self.ended || std::thread::panicking() {
            return;
        }
        // Another thread may have panicked with the state locked. This task
        // has not, and ends its session all the same.
        let mut state = self
            .rt
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        end_session_in(&mut state, self.id, self.peer_id, &self.fp, self.generation);
        // The mesh loop left the row of the address in place while it
        // showed a link, and goes over its rows once more.
        state.mesh.peers_wake.notify_one();
    }
}

fn pinned_equals(expected: &[u8], peer_spki: &[u8]) -> bool {
    expected == peer_spki || (expected.len() == 32 && mesh_id(peer_spki).as_slice() == expected)
}

fn claim_configured_address(state: &mut State, id: LinkId, address: String) {
    for old in state.links.claim_mesh_address(id, address) {
        #[cfg(not(test))]
        let LinkId::Mesh(peer_id) = old;
        #[cfg(test)]
        let LinkId::Mesh(peer_id) = old
        else {
            unreachable!("only mesh links claim addresses")
        };
        if state.mesh.arbitration.remove(&peer_id).is_some() {
            state.mesh.admitted_members.remove(&peer_id);
            // The address leads to another device now. The link of the one
            // that had it ends here, and not when its session does.
            let fp = state
                .links
                .try_get(old)
                .map(|link| link.mesh_fingerprint.clone())
                .unwrap_or_default();
            if !fp.is_empty() {
                links_ended(&mut state.mesh.peers, Some(&fp));
            }
            settle_superseded(state, old);
        }
        if state.retains_mesh_link(old) {
            // Identity-bound controls/subscriptions may need this entry,
            // but they must not leave a stale name or fingerprint routable.
            let link = state.links.insert(old);
            link.mesh_raw_name.clear();
            link.mesh_label.clear();
        } else {
            state.links.remove(old);
        }
    }
    restamp_mesh_labels(state);
    state.mesh.mesh_links = state.links.mesh_count();
}

fn settle_superseded(state: &mut State, id: LinkId) {
    if let Some(link) = state.links.try_get(id) {
        let generation = link.connection.generation;
        state.mesh.live_sockets = state.mesh.live_sockets.saturating_sub(1);
        settle_generation(state, id, generation);
        state.links.clear_connection(id);
    }
    state.mesh.wake.notify_waiters();
}

/// A newer connection of the same device takes the link over. The one in use
/// is no longer written, and is read until it closes.
fn supersede(state: &mut State, id: LinkId) {
    if let Some(link) = state.links.try_get_mut(id) {
        link.connection.supersede();
        state.mesh.live_sockets = state.mesh.live_sockets.saturating_sub(1);
    }
    state.mesh.wake.notify_waiters();
}

/// Whether `generation` is a replaced connection that is still being read.
fn drains(rt: &Shared, id: LinkId, generation: u64) -> bool {
    rt.state
        .lock()
        .unwrap()
        .links
        .try_get(id)
        .is_some_and(|link| link.connection.draining == Some(generation))
}

/// Whether frames read from `generation` are still handled.
fn serves(rt: &Shared, id: LinkId, peer_id: [u8; 32], generation: u64) -> bool {
    !stale_generation(rt, peer_id, generation) || drains(rt, id, generation)
}

fn settle_generation(state: &mut State, id: LinkId, generation: u64) {
    if let Some(link) = state.links.try_get_mut(id) {
        link.connection.settle_generation(generation);
    }
}

fn attach_status(
    live: &mut MeshLive,
    configured_address: Option<String>,
    fp: String,
    name: String,
    pinned: bool,
    connected: Option<&str>,
    tls_kx: Option<&str>,
) {
    if let Some(address) = &configured_address {
        // A dial to this address authenticated the device: a row that held
        // the address bare is folded into the row of the device.
        live.peers.retain(|peer| {
            peer.configured || !peer.fingerprint.is_empty() || &peer.address != address
        });
    }
    let addr_idx = configured_address.as_ref().and_then(|address| {
        live.peers
            .iter()
            .position(|peer| peer.configured && &peer.address == address)
    });
    // The row of the device: the one that shows its link, when it has one.
    // A row that took its name later can stand ahead of that one.
    let of_device = |peer: &PeerLive| !fp.is_empty() && peer.fingerprint == fp;
    let fp_idx = live
        .peers
        .iter()
        .position(|peer| of_device(peer) && peer.state.starts_with("connected"))
        .or_else(|| live.peers.iter().position(of_device));
    let idx = match (addr_idx, fp_idx) {
        (Some(addr), Some(other)) if addr != other => {
            live.peers.remove(other);
            Some(if other < addr { addr - 1 } else { addr })
        }
        (Some(addr), _) => Some(addr),
        (None, Some(fp_idx)) => Some(fp_idx),
        (None, None) => None,
    };
    if let Some(idx) = idx {
        let row = &mut live.peers[idx];
        if let Some(address) = configured_address {
            row.address = address;
            row.configured = true;
        }
        row.fingerprint = fp.clone();
        row.name = name.clone();
        if let Some(state) = connected {
            row.state = state.into();
            row.reason.clear();
            row.retry_at_ms = None;
            if let Some(kx) = tls_kx {
                row.tls_kx = kx.to_string();
                row.rtt_ms = None;
            }
        }
        if row.configured {
            row.pinned = pinned || row.pinned;
        } else {
            row.pinned = pinned;
        }
    } else {
        live.peers.push(PeerLive {
            configured: configured_address.is_some(),
            address: configured_address.unwrap_or_default(),
            pinned,
            state: connected.unwrap_or("connecting").into(),
            fingerprint: fp.clone(),
            name: name.clone(),
            tls_kx: tls_kx.unwrap_or_default().to_string(),
            ..PeerLive::default()
        });
    }
    // The device has a row for each of its addresses. Those that carry a
    // name carry the one of its link.
    name_rows(&mut live.peers, &fp, &name);
    if live
        .peers
        .iter()
        .any(|peer| peer.configured && peer.fingerprint == fp)
    {
        live.peers
            .retain(|peer| peer.configured || peer.fingerprint != fp);
    }
    if connected.is_some() {
        // The device is linked: its other addresses are not dialled until
        // the link ends, so their rows stop saying that they are.
        for peer in &mut live.peers {
            if peer.fingerprint == fp
                && !peer.state.starts_with("connected")
                && peer.state != "self"
            {
                peer.state = "standby".into();
                peer.reason.clear();
                peer.retry_at_ms = None;
            }
        }
    }
}

/// Call the device of a link by `name` from now on, in its label and on its
/// rows. Returns whether the link went by another name. An entry without a
/// name is left without one: it is that of a device whose address leads to
/// another now, kept for a control or a subscription, and is not to be
/// found by name. `admit` names the device when it links again.
fn relabel(state: &mut State, id: LinkId, fp: &str, name: String) -> bool {
    let label = sanitise_label(&name);
    let other = |raw: &str| !raw.is_empty() && raw != label;
    let Some(link) = state
        .links
        .try_get_mut(id)
        .filter(|link| other(&link.mesh_raw_name))
    else {
        return false;
    };
    link.mesh_raw_name = label;
    restamp_mesh_labels(state);
    name_rows(&mut state.mesh.peers, fp, &name);
    true
}

/// Give the rows of the device `fp` that carry a name the one it goes by
/// now. `mesh status` lists a device once, under the first name its rows
/// have. A row without a name stays without one. Returns whether a row went
/// by another name.
fn name_rows(rows: &mut [PeerLive], fp: &str, name: &str) -> bool {
    let named =
        |row: &&mut PeerLive| !fp.is_empty() && row.fingerprint == fp && !row.name.is_empty();
    let mut renamed = false;
    for row in rows.iter_mut().filter(named).filter(|row| row.name != name) {
        row.name = name.to_string();
        renamed = true;
    }
    renamed
}

/// The name the rows of the device `fp` go by: the one on the row of its
/// link, or else on any of its rows.
fn row_name(rows: &[PeerLive], fp: &str) -> Option<String> {
    let named = |row: &&PeerLive| !fp.is_empty() && row.fingerprint == fp && !row.name.is_empty();
    let linked = rows
        .iter()
        .find(|row| named(row) && row.state.starts_with("connected"));
    linked
        .or_else(|| rows.iter().find(named))
        .map(|row| row.name.clone())
}

/// The name a device is known by here: that of the newest credential this
/// machine holds for it. That is the one the device presents, unless the
/// root has since issued it another that reached this machine in a
/// credential bundle: a device does not get a former name back by presenting
/// an earlier credential that has not expired yet.
///
/// The newer of two credentials is the one that expires later, which relies
/// on the root's clock. A root whose clock was set back, or one transferred
/// to a machine whose clock runs behind, issues a credential that expires
/// before the one it replaces. The other machines then keep to the earlier
/// one, and to its name, until the root issues one that expires later or
/// the earlier one has expired. The root itself does not name devices this
/// way: see `registry_name`.
fn newest_name(mesh: &MeshLive, fp: &str, presented: &str, presented_not_after: u64) -> String {
    let later = mesh.bundle.get(fp).filter(|held| {
        identity::issued_member_expiry(held).is_some_and(|expiry| expiry > presented_not_after)
    });
    let name = later.and_then(|held| identity::issued_member_name(held));
    shown_name(fp, name.as_deref().unwrap_or(presented))
}

/// `name` as this machine shows it for the device `fp`.
fn shown_name(fp: &str, name: &str) -> String {
    let name = sanitise_peer_name(name);
    if name.is_empty() {
        fp[..8].to_string()
    } else {
        name
    }
}

/// What the root's registry calls a device, if it lists it. The root names
/// a device by this when it opens a link to it, and by nothing the device
/// presents or another machine passes on afterwards.
async fn registry_name(local: &LocalIdentity, spki: &[u8]) -> Option<String> {
    let (dir, spki) = (local.identity_dir().to_path_buf(), spki.to_vec());
    let name =
        tokio::task::spawn_blocking(move || RootAuthority::load(&dir).ok()?.member_name(&spki));
    name.await.ok().flatten()
}

/// The name a device goes by while a link to it is up: the one in the newest
/// credential it has shown on that link. A dial of the device that does not
/// become the link may carry an older credential, and does not rename it.
fn linked_name(live: &MeshLive, fp: &str) -> Option<String> {
    live.peers
        .iter()
        .find(|row| row.fingerprint == fp && row.state.starts_with("connected"))
        .map(|row| row.name.clone())
}

/// Update the row of the dialer for `address`, whatever the address came
/// from: the configuration, the peer book, gossip or a LAN beacon.
fn set_peer(rt: &Shared, address: &str, update: impl FnOnce(&mut PeerLive)) {
    let mut state = rt.state.lock().unwrap();
    if let Some(row) = row_at(&mut state.mesh.peers, address) {
        update(row);
    }
}

/// The row of an address that is about to be dialled. Its device may have
/// linked since the dialer looked: a row that shows that link, or stands by
/// for it, goes on saying so.
fn dialling(rt: &Shared, address: &str) {
    set_peer(rt, address, |row| {
        if row.state.starts_with("connected") || row.state == "standby" {
            return;
        }
        row.state = "connecting".into();
        row.reason.clear();
        row.retry_at_ms = None;
        row.rtt_ms = None;
    });
}

/// The row of an address whose dial failed. The device may have linked from
/// its side during the dial: the row then says so, and is not dialled.
fn dial_failed(rt: &Shared, address: &str, reason: String, retry_at: u64) {
    set_peer(rt, address, |row| {
        if row.state.starts_with("connected") || row.state == "standby" {
            return;
        }
        row.state = "backoff".into();
        row.reason = reason;
        row.retry_at_ms = Some(retry_at);
        row.rtt_ms = None;
    });
}

/// The row a dialer of `address` writes to: the configured one where two
/// rows have the address.
fn row_at<'a>(rows: &'a mut [PeerLive], address: &str) -> Option<&'a mut PeerLive> {
    let idx = rows
        .iter()
        .position(|peer| peer.configured && peer.address == address)
        .or_else(|| rows.iter().position(|peer| peer.address == address))?;
    rows.get_mut(idx)
}

/// Put the row of an address on standby for the link of `peer_id`. That link
/// may have ended since the dialer looked: the row then stays as the end of
/// the link left it.
fn stand_by(rt: &Shared, address: &str, peer_id: [u8; 32]) {
    let mut state = rt.state.lock().unwrap();
    if !state.mesh.arbitration.contains_key(&peer_id) {
        return;
    }
    if let Some(row) = row_at(&mut state.mesh.peers, address) {
        if !row.state.starts_with("connected") {
            row.state = "standby".into();
            row.reason.clear();
            row.retry_at_ms = None;
        }
    }
}

/// Give the dialer of `peer` a row when it has none: the row was folded into
/// the row of its device while that was linked through another address.
fn ensure_row(rt: &Shared, peer: &MeshPeer) {
    let mut state = rt.state.lock().unwrap();
    if state
        .mesh
        .peers
        .iter()
        .any(|row| row.address == peer.address)
    {
        return;
    }
    let fingerprint = if peer.key.is_empty() {
        state
            .mesh
            .address_owner
            .get(&peer.address)
            .cloned()
            .unwrap_or_default()
    } else {
        peer.key.clone()
    };
    let name = state
        .mesh
        .peers
        .iter()
        .find(|row| !fingerprint.is_empty() && row.fingerprint == fingerprint)
        .map(|row| row.name.clone())
        .unwrap_or_default();
    let configured = rt
        .cfg
        .mesh
        .as_ref()
        .is_some_and(|mesh| mesh.peers.iter().any(|p| p.address == peer.address));
    state.mesh.peers.push(PeerLive {
        address: peer.address.clone(),
        pinned: !peer.key.is_empty(),
        configured,
        fingerprint,
        name,
        state: "connecting".into(),
        ..PeerLive::default()
    });
}

async fn send_renewal_credential(
    rt: &Shared,
    local: &Arc<LocalIdentity>,
    admitted: &super::handshake::Admitted,
    stream: &mut (impl Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
              + Sink<Message>
              + Unpin),
) -> Result<(), String> {
    let now = rt.clock.now_ms();
    let issued = tokio::task::spawn_blocking({
        let rt = rt.clone();
        let dir = local.identity_dir().to_path_buf();
        let presented = admitted.presented.clone();
        let spki = admitted.peer_spki.clone();
        move || {
            write_registry_under_gate(&rt, &dir, || {
                let mut root = RootAuthority::load(&dir)?;
                root.renew(&presented, &spki, now, DEFAULT_MEMBER_VALIDITY_MS)
            })
        }
    })
    .await;
    let credential = match issued {
        Ok(Ok(credential)) => credential,
        failed => {
            let cause = match failed {
                Ok(Err(refused)) => refused.to_string(),
                _ => "the renewal did not finish".into(),
            };
            close_replaced(stream).await;
            return Err(cause);
        }
    };
    let dir = local.identity_dir().to_path_buf();
    let fp = fingerprint(&admitted.peer_spki);
    let _ = store_issued(&dir, &fp, credential.as_bytes());
    remember_issued(rt, &fp, credential.as_bytes());
    let frame = json!({
        "type": "credential",
        "v": 1,
        "credential": base64_encode(credential.as_bytes())
    });
    // A member whose clock is behind took this for an ordinary link, and
    // runs it as the upgrade agreed, which may be v2.
    let frame = on_wire(admitted.wire2, Message::Text(frame.to_string().into()));
    let sent = tokio::time::timeout(WRITE_TIMEOUT, async {
        if admitted.wire2 {
            let settings = Message::Binary(crate::wire::settings().into());
            futures_util::SinkExt::send(stream, settings).await.map_err(drop)?;
        }
        futures_util::SinkExt::send(stream, frame.ok_or(())?)
            .await
            .map_err(drop)
    })
    .await;
    let sent = matches!(sent, Ok(Ok(())));
    let mut reader = crate::wire::direct::DirectReader::default();
    let answer = async {
        loop {
            let value = match stream.next().await {
                Some(Ok(Message::Text(text))) if !admitted.wire2 => {
                    serde_json::from_str::<Value>(&text).ok()
                }
                Some(Ok(Message::Binary(bytes))) if admitted.wire2 => match reader.read(&bytes) {
                    // The greeting of the member.
                    Ok(None) => continue,
                    Ok(value) => value,
                    Err(_) => return true,
                },
                Some(Ok(Message::Text(_) | Message::Binary(_))) => return true,
                _ => return false,
            };
            return value.is_some_and(|value| str_field(&value, "type") != "credential");
        }
    };
    let protocol_error = tokio::time::timeout(Duration::from_secs(1), answer)
        .await
        .unwrap_or(false);
    if protocol_error {
        close_stream(stream, CloseCode::Protocol, "protocol error").await;
    } else {
        close_replaced(stream).await;
    }
    if sent {
        Ok(())
    } else {
        Err("the new credential could not be sent to it".into())
    }
}

async fn receive_renewal_credential(
    rt: &Shared,
    mut stream: impl Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Sink<Message>
        + Unpin,
) {
    let deadline = std::time::Instant::now() + CONNECT_TIMEOUT;
    let mut reader = crate::wire::direct::DirectReader::default();
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            break;
        }
        match tokio::time::timeout(left, stream.next()).await {
            Ok(Some(Ok(message @ (Message::Text(_) | Message::Binary(_))))) => {
                // A renewal is JSON. A peer that took this device for a
                // member talks as it agreed on the upgrade, which may be v2.
                let value = match message {
                    Message::Text(text) => serde_json::from_str::<Value>(&text).ok().map(Some),
                    Message::Binary(bytes) => reader.read(&bytes).ok(),
                    _ => None,
                };
                let Some(value) = value else {
                    break;
                };
                let Some(value) = value else {
                    continue;
                };
                match str_field(&value, "type") {
                    "credential" => {
                        handle_own_credential(rt, &value).await;
                        break;
                    }
                    // Clock skew can make the root admit us as a normal
                    // member and publish a snapshot before the renewal.
                    "snapshot" | "mesh_endpoints" | "" => {}
                    _ => break,
                }
            }
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)))) => {}
            _ => break,
        }
    }
    close_replaced(&mut stream).await;
}

async fn authorize_at_root(
    rt: &Shared,
    local: &LocalIdentity,
    admitted: &super::handshake::Admitted,
) -> Result<Option<identity::CredentialBytes>, identity::IdentityError> {
    use identity::IdentityError;
    let rt = rt.clone();
    let dir = local.identity_dir().to_path_buf();
    let root_spki = local.root_spki().to_vec();
    let admitted = admitted.clone();
    let now = rt.clock.now_ms();
    tokio::task::spawn_blocking(move || {
        let load = || {
            let root = RootAuthority::load(&dir)?;
            if root.root_spki() != root_spki {
                return Err(IdentityError::Malformed);
            }
            Ok(root)
        };
        if admitted.kind == CredentialKind::First {
            let credential = write_registry_under_gate(&rt, &dir, || {
                load()?.admit_first(
                    &admitted.presented,
                    &admitted.peer_spki,
                    now,
                    DEFAULT_MEMBER_VALIDITY_MS,
                )
            })?;
            if load()?.is_revoked(&admitted.peer_spki)? {
                return Err(IdentityError::Revoked);
            }
            let fp = fingerprint(&admitted.peer_spki);
            match identity::store_latest_issued(&dir, &fp, credential.as_bytes()) {
                Ok(latest) => remember_issued(&rt, &fp, &latest),
                Err(IdentityError::Revoked) => return Err(IdentityError::Revoked),
                Err(_) => remember_issued(&rt, &fp, credential.as_bytes()),
            }
            // The retry is idempotent on the wire; the cache remains current.
            Ok(Some(credential))
        } else if load()?.is_revoked(&admitted.peer_spki)? {
            Err(IdentityError::Revoked)
        } else {
            Ok(None)
        }
    })
    .await
    .map_err(|_| IdentityError::Io)?
}

/// Issue a member a credential on the link it has just opened, when the one
/// it presented is past its renewal half-life or names the device otherwise
/// than the registry does.
async fn issue_due_member(
    rt: &Shared,
    local: &Arc<LocalIdentity>,
    admitted: &super::handshake::Admitted,
    out: &mpsc::Sender<Message>,
) {
    let now = rt.clock.now_ms();
    let due = renewal_due(&admitted.presented, now).unwrap_or(true);
    let issued = tokio::task::spawn_blocking({
        let rt = rt.clone();
        let dir = local.identity_dir().to_path_buf();
        let spki = admitted.peer_spki.clone();
        let presented_name = admitted.peer_name.clone();
        move || {
            let renamed = || {
                RootAuthority::load(&dir).is_ok_and(|root| {
                    root.member_name(&spki)
                        .is_some_and(|name| name != presented_name)
                })
            };
            if !due && !renamed() {
                return Ok(None);
            }
            write_registry_under_gate(&rt, &dir, || {
                let mut root = RootAuthority::load(&dir)?;
                root.issue_for(&spki, now, DEFAULT_MEMBER_VALIDITY_MS)
            })
            .map(Some)
        }
    })
    .await;
    let Ok(Ok(Some(credential))) = issued else {
        return;
    };
    let frame = json!({
        "type": "credential",
        "v": 1,
        "credential": base64_encode(credential.as_bytes())
    });
    let _ = enqueue_write(out, Message::Text(frame.to_string().into())).await;
    let dir = local.identity_dir().to_path_buf();
    let fp = fingerprint(&admitted.peer_spki);
    let _ = store_issued(&dir, &fp, credential.as_bytes());
    remember_issued(rt, &fp, credential.as_bytes());
    broadcast_bundle(rt);
}

async fn wait_install_gate() {
    let Ok(path) = std::env::var("PI_FAMULUS_MESH_HOLD_INSTALL") else {
        return;
    };
    let path = Path::new(&path);
    while path.exists() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Black-box tests stop the daemon at a point of its work for as long as
/// the file that the environment variable `var` names exists. While it
/// waits there, a file of that name with `.held` added exists too.
/// PI_FAMULUS_MESH_HOLD_PRESENT stops a device between storing a credential
/// and presenting it, PI_FAMULUS_MESH_HOLD_REGISTRY_WRITE the root between
/// reading the state of its mesh directory and writing its registry, and
/// PI_FAMULUS_MESH_HOLD_ADMISSION a machine between authorizing a device
/// and showing its link, and PI_FAMULUS_MESH_HOLD_SESSION a machine between
/// showing a link and starting its session.
#[cfg(feature = "test-clock")]
fn test_hold(var: &str) {
    let Ok(path) = std::env::var(var) else {
        return;
    };
    while Path::new(&path).exists() {
        let _ = std::fs::write(format!("{path}.held"), b"");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Black-box tests make the daemon fail at a point of its work for as long
/// as the file that the environment variable `var` names exists.
/// PI_FAMULUS_MESH_FAIL_REGISTRY_READ fails the reading of the registry that
/// a machine was handed with the root key.
#[cfg(feature = "test-clock")]
fn test_fault(var: &str) -> bool {
    std::env::var(var).is_ok_and(|path| Path::new(&path).exists())
}

async fn handle_own_credential(rt: &Shared, v: &Value) {
    if v["v"] != 1 {
        return;
    }
    wait_install_gate().await;
    let Some(bytes) = v["credential"].as_str().and_then(base64_decode) else {
        return;
    };
    let live = {
        let state = rt.state.lock().unwrap();
        state.mesh.live_identity.clone()
    };
    let Some(live) = live else {
        return;
    };
    let local = live.read().unwrap().clone();
    let now = rt.clock.now_ms();
    let _ = tokio::task::spawn_blocking({
        let rt = rt.clone();
        let live = live.clone();
        let dir = local.identity_dir().to_path_buf();
        let root = local.root_spki().to_vec();
        let device = local.device_spki().to_vec();
        move || {
            let (presentation, not_after) = write_membership_under_gate(&rt, &dir, || {
                let state = rt.state.lock().unwrap();
                let current = if state.mesh.local_kind.as_deref() == Some("first") {
                    0
                } else {
                    state.mesh.local_not_after.unwrap_or(0)
                };
                drop(state);
                install_own_member(&dir, &root, &device, &bytes, now, current)
            })?;
            {
                let mut slot = live.write().unwrap();
                *slot = slot.with_replaced_presentation(presentation.clone());
            }
            {
                let mut state = rt.state.lock().unwrap();
                state.mesh.local_not_after = Some(not_after);
                state.mesh.local_kind = Some("member".into());
                state.mesh.renewal_due_at = renewal_due_at(&presentation).ok();
                if state.mesh.reason.starts_with("first credential:") {
                    state.mesh.reason.clear();
                }
                state.mesh.wake.notify_waiters();
            }
            #[cfg(feature = "test-clock")]
            test_hold("PI_FAMULUS_MESH_HOLD_PRESENT");
            // Presented here and not after the await: the link that brought
            // the credential may close meanwhile, which drops the caller, and
            // the other peers are still owed what was installed.
            broadcast_presentation(&rt, &presentation);
            Ok::<_, identity::IdentityError>(())
        }
    })
    .await;
}

async fn handle_presentation(rt: &Shared, id: LinkId, generation: u64, v: &Value) {
    if v["v"] != 1 {
        return;
    }
    let Some(bytes) = v["presentation"].as_str().and_then(base64_decode) else {
        return;
    };
    let now = rt.clock.now_ms();
    let (local, is_root, spki) = {
        let state = rt.state.lock().unwrap();
        let Some(local) = state
            .mesh
            .live_identity
            .as_ref()
            .and_then(|slot| slot.read().ok().map(|local| local.clone()))
        else {
            return;
        };
        let Some(link) = state.links.try_get(id) else {
            return;
        };
        if !link.connection.serves(generation) {
            return;
        }
        (local, state.mesh.is_root, link.mesh_peer_spki.clone())
    };
    let Ok(verified) = identity::verify(local.root_spki(), Some(&bytes), &spki, now) else {
        return;
    };
    if verified.kind != CredentialKind::Member {
        return;
    }
    if is_root {
        let authorized = tokio::task::spawn_blocking(move || {
            RootAuthority::load(local.identity_dir()).is_ok_and(|root| {
                root.root_spki() == local.root_spki() && matches!(root.is_revoked(&spki), Ok(false))
            })
        })
        .await;
        if !matches!(authorized, Ok(true)) {
            return;
        }
    }
    let mut state = rt.state.lock().unwrap();
    #[cfg_attr(not(test), allow(irrefutable_let_patterns))]
    if let LinkId::Mesh(peer_id) = id {
        state.mesh.admitted_members.insert(peer_id);
    }
    let Some(fp) = state
        .links
        .try_get(id)
        .map(|link| fingerprint(&link.mesh_peer_spki))
    else {
        return;
    };
    let name = newest_name(&state.mesh, &fp, &verified.name, verified.not_after);
    let Some(link) = state.links.try_get_mut(id) else {
        return;
    };
    let connection = &mut link.connection;
    if connection.serves(generation) && verified.not_after > connection.peer_not_after {
        connection.peer_not_after = verified.not_after;
        // The root renames a device by issuing it a credential under the new
        // name. Relabel the link the device presents it on. The root itself
        // named the link after its registry when it opened, and keeps to it.
        if !is_root {
            relabel(&mut state, id, &fp, name);
        }
        state.mesh.wake.notify_waiters();
    }
}

async fn handle_bundle(rt: &Shared, v: &Value) {
    if v["v"] != 1 {
        return;
    }
    let Some(entries) = v["credentials"].as_array() else {
        return;
    };
    if entries.len() > 256 {
        mesh_log("credential bundle exceeds 256 entries; dropping");
        return;
    }
    let live = {
        let state = rt.state.lock().unwrap();
        state.mesh.live_identity.clone()
    };
    let Some(live) = live else {
        return;
    };
    let local = live.read().unwrap().clone();
    let now = rt.clock.now_ms();
    let mut newer_self = None;
    let mut changed = false;
    for entry in entries {
        let Some(bytes) = entry.as_str().and_then(base64_decode) else {
            continue;
        };
        let Ok(verified) = identity::verify_member_anywhere(local.root_spki(), &bytes, now) else {
            continue;
        };
        let fp = fingerprint(&verified.spki);
        {
            let mut state = rt.state.lock().unwrap();
            let newer = state.mesh.bundle.get(&fp).is_none_or(|old| {
                identity::verify_member_anywhere(local.root_spki(), old, now)
                    .map(|prev| verified.not_after > prev.not_after)
                    .unwrap_or(true)
            });
            if newer {
                state.mesh.bundle.insert(fp.clone(), bytes.clone());
                changed = true;
                // A link to the device that is already up goes by the later
                // credential from now on, as one opened after this would.
                // The root goes by its registry instead.
                let id = LinkId::Mesh(mesh_id(&verified.spki));
                let later = state
                    .links
                    .try_get(id)
                    .is_some_and(|link| verified.not_after > link.connection.peer_not_after);
                if later && !state.mesh.is_root {
                    relabel(&mut state, id, &fp, shown_name(&fp, &verified.name));
                }
            }
        }
        if verified.spki == local.device_spki() {
            let current = rt.state.lock().unwrap().mesh.local_not_after.unwrap_or(0);
            if verified.not_after > current {
                newer_self = Some(bytes);
            }
        }
    }
    if let Some(bytes) = newer_self {
        handle_own_credential(
            rt,
            &json!({
                "type": "credential",
                "v": 1,
                "credential": base64_encode(&bytes)
            }),
        )
        .await;
    }
    if changed {
        broadcast_bundle(rt);
    }
}

fn broadcast_presentation(rt: &Shared, presentation: &[u8]) {
    let frame = json!({
        "type": "presentation",
        "v": 1,
        "presentation": base64_encode(presentation)
    });
    rt.state.lock().unwrap().links.try_send_all_mesh(frame);
}

/// What is known of the traffic of one connection.
#[derive(Default)]
pub(crate) struct Traffic {
    outflow: std::sync::Mutex<Backlog>,
    /// Bytes read from the socket so far: a frame still arriving moves it.
    pub(crate) inbound: Arc<std::sync::atomic::AtomicU64>,
    /// The writer is in the middle of a frame.
    writing: std::sync::atomic::AtomicBool,
    /// Bytes written after the last ping.
    since_ping: std::sync::atomic::AtomicU64,
    /// When the last chunk of a transfer was handed to the socket.
    transferred: std::sync::Mutex<Option<tokio::time::Instant>>,
    /// The size of the transfer in progress, or none.
    transfer: std::sync::atomic::AtomicU64,
}

/// How long the end of a transfer may still be on its way once the socket has
/// taken it, on a link slower than the backlog assumes.
const TRANSFER_TAIL: Duration = Duration::from_secs(10);

impl Traffic {
    /// Whether bytes are still on their way: ours out, or enough of the peer's
    /// in since `heard`, which is moved up. A ping or a pong is not enough.
    pub(crate) fn moving(&self, heard: &mut u64) -> bool {
        let read = self.inbound.load(Ordering::Relaxed);
        let arrived = read.saturating_sub(std::mem::replace(heard, read)) >= 4 * 1024;
        arrived
            || self.writing.load(Ordering::Relaxed)
            || !self.outflow.lock().unwrap().remaining().is_zero()
            || self.sending()
    }

    /// A transfer of ours is being written, or its end is still on the way.
    fn sending(&self) -> bool {
        self.transfer.load(Ordering::Relaxed) != 0
            || self
                .transferred
                .lock()
                .unwrap()
                .is_some_and(|at| at.elapsed() < TRANSFER_TAIL)
    }

    /// A stall within a transfer is given the time the whole frame would
    /// have had if it were written in one piece.
    fn stall_allowance(&self) -> Duration {
        crate::intercom::frame::transfer_time(self.transfer.load(Ordering::Relaxed) as usize)
    }
}

#[cfg(test)]
impl Traffic {
    /// As if `bytes` had just been handed to the socket.
    pub(crate) fn queued(&self, bytes: usize) {
        self.outflow.lock().unwrap().add(bytes);
    }
}

/// Counters say nothing of who was admitted: two admissions compare alike.
impl PartialEq for Traffic {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}
impl Eq for Traffic {}

/// The channel a link is written through. What is pushed to the writer of
/// the link waits in it until the session of the link writes it.
type Pushes = (
    mpsc::Sender<crate::intercom::Push>,
    mpsc::Receiver<crate::intercom::Push>,
);

fn pushes() -> Pushes {
    mpsc::channel(128)
}

/// A frame sent outside the writer, as it goes on the wire.
fn on_wire(wire2: bool, message: Message) -> Option<Message> {
    let Message::Text(text) = &message else {
        return Some(message);
    };
    if !wire2 {
        return Some(message);
    }
    let value = serde_json::from_str::<Value>(text).ok()?;
    let frame = crate::wire::direct::encode(&value)?;
    Some(Message::Binary(crate::wire::encode(&frame)?.into()))
}

fn is_settings(message: &Message) -> bool {
    let Message::Binary(bytes) = message else {
        return false;
    };
    matches!(
        crate::wire::Reader::default().read(bytes),
        Ok(Some((frame, _)))
            if matches!(frame.kind, Some(crate::wire::pb::frame::Kind::Settings(_)))
    )
}

/// The only writer of a connection. A write that fails or takes too long ends
/// it, and the session with it.
async fn write_frames(
    mut sink: impl Sink<Message> + Unpin,
    out: &mut mpsc::Receiver<Message>,
    traffic: &Traffic,
    wire2: bool,
    claim: impl Fn(&str) -> bool,
) {
    let mut outbox = Outbox::default();
    loop {
        if wire2 {
            outbox.fill(out);
        }
        let message = match outbox.next(&claim) {
            Some(message) => message,
            None => match out.recv().await {
                Some(message) if wire2 => {
                    outbox.push(message);
                    continue;
                }
                Some(message) => message,
                None => break,
            },
        };
        let close = message.is_close();
        traffic.transfer.store(outbox.whole() as u64, Ordering::Relaxed);
        let budget = WRITE_TIMEOUT
            + traffic.outflow.lock().unwrap().add(message.len())
            + traffic.stall_allowance();
        if message.is_ping() {
            traffic.since_ping.store(0, Ordering::Relaxed);
        } else {
            traffic.since_ping.fetch_add(message.len() as u64, Ordering::Relaxed);
        }
        traffic.writing.store(true, Ordering::Relaxed);
        let written = tokio::time::timeout(budget, sink.send(message)).await;
        // A transfer in progress is the link moving, between chunks too.
        let mid_transfer = outbox.mid_transfer();
        if outbox.ended_transfer() {
            *traffic.transferred.lock().unwrap() = Some(tokio::time::Instant::now());
        }
        traffic.writing.store(mid_transfer, Ordering::Relaxed);
        if !mid_transfer {
            traffic.transfer.store(0, Ordering::Relaxed);
        }
        if !matches!(written, Ok(Ok(()))) || close
        {
            break;
        }
    }
}

/// On a v2 link a request counts as written once its first message is handed
/// to the socket. False for one that is settled already: a link that was cut
/// or replaced before then has answered it as not written.
fn claim_write(rt: &Shared, id: LinkId, generation: u64, request: &str) -> bool {
    let mut state = rt.state.lock().unwrap();
    let Some(link) = state.links.try_get_mut(id) else {
        return false;
    };
    let key = (generation, request.to_owned());
    if !link.connection.pending.contains_key(&key) {
        return false;
    }
    link.connection.written.insert(key);
    true
}

#[allow(clippy::too_many_arguments)] // Keep authenticated peer/session provenance explicit at this transport seam.
async fn session(
    rt: Shared,
    id: LinkId,
    mut stream: impl futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Sink<Message>
        + Unpin
        + Send
        + 'static,
    peer_id: [u8; 32],
    fp: String,
    generation: u64,
    local: Arc<LocalIdentity>,
    admitted: super::handshake::Admitted,
    redeemed_first: bool,
    configured_address: Option<String>,
    remote_ip: Option<IpAddr>,
    local_ip: Option<IpAddr>,
    work: &MeshWork,
    pushes: Pushes,
    initial_frame: Option<Result<Message, tokio_tungstenite::tungstenite::Error>>,
) {
    if *rt.stop.subscribe().borrow() {
        close_replaced(&mut stream).await;
        end_session(&rt, id, peer_id, &fp, generation);
        return;
    }
    let (sink, incoming) = stream.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(64);
    let mut writer = JoinSet::new();
    let traffic = admitted.traffic.clone();
    let wire2 = admitted.wire2;
    writer.spawn({
        let rt = rt.clone();
        async move {
            let claim = |request: &str| claim_write(&rt, id, generation, request);
            write_frames(sink, &mut out_rx, &traffic, wire2, claim).await
        }
    });
    drive_session(
        rt,
        id,
        peer_id,
        fp,
        generation,
        local,
        admitted,
        redeemed_first,
        configured_address,
        remote_ip,
        local_ip,
        work,
        &out_tx,
        pushes,
        futures_util::stream::iter(initial_frame).chain(incoming),
    )
    .await;
    drop(out_tx);
    // Best-effort close flush; never detach a writer or wait indefinitely on
    // a blocked peer. Dropping the JoinSet aborts any remaining socket write.
    let _ = tokio::time::timeout(CLOSE_FLUSH_TIMEOUT, writer.join_next()).await;
}

#[allow(clippy::too_many_arguments)] // These values bind the socket to its authenticated generation.
async fn drive_session(
    rt: Shared,
    id: LinkId,
    peer_id: [u8; 32],
    fp: String,
    generation: u64,
    local: Arc<LocalIdentity>,
    admitted: super::handshake::Admitted,
    redeemed_first: bool,
    configured_address: Option<String>,
    remote_ip: Option<IpAddr>,
    local_ip: Option<IpAddr>,
    work: &MeshWork,
    out_tx: &mpsc::Sender<Message>,
    (tx, mut rx): Pushes,
    mut incoming: impl futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + Unpin,
) {
    let wake = rt.state.lock().unwrap().mesh.wake.clone();
    let mut wake_epoch = rt.state.lock().unwrap().mesh.wake_epoch;
    // The next ping is the check after a wake.
    let mut waking = false;
    let mut stop = rt.stop.subscribe();
    let writer = SocketWriter {
        rt: &rt,
        peer_id,
        generation,
        out: out_tx,
        wake: &wake,
        traffic: &admitted.traffic,
        wire2: admitted.wire2,
    };
    let superseded = || drains(&rt, id, generation);
    loop {
        {
            let mut state = rt.state.lock().unwrap();
            let Some(link) = state.links.try_get_mut(id) else {
                drop(state);
                teardown(&rt, id, peer_id, &fp, generation, &mut rx);
                return;
            };
            if link.connection.draining == Some(generation) {
                break;
            }
            if link.connection.generation != generation {
                drop(state);
                teardown(&rt, id, peer_id, &fp, generation, &mut rx);
                return;
            }
            if link.control_outbox.is_empty() {
                link.connection.writer = Some(tx.clone());
                link.connection.traffic = admitted.traffic.clone();
                state.mesh.mesh_links = state.links.mesh_count();
                break;
            }
        }
        let Ok(permit) = writer.reserve().await else {
            if superseded() {
                continue;
            }
            teardown(&rt, id, peer_id, &fp, generation, &mut rx);
            return;
        };
        // Don't remove parked controls until the writer has capacity. In
        // particular, an aborted reload must leave the rest of the deque intact.
        let mut state = rt.state.lock().unwrap();
        if let Some(link) = state
            .links
            .try_get_mut(id)
            .filter(|link| link.connection.generation == generation)
        {
            if let Some(frame) = link.control_outbox.pop_front() {
                permit.send(Message::Text(frame.to_string().into()));
            }
        }
    }
    // False when this connection is only read from the start: the tie-break
    // kept the one in use, or a newer one arrived while this one started.
    let live = !superseded();
    if redeemed_first && live {
        broadcast_bundle(&rt);
    }
    // A credential this device installed while the connection was being set
    // up was presented on the links it had then. Present it on this one too.
    let current = current_local(&rt, &local);
    if live && !Arc::ptr_eq(&current, &local) {
        let frame = json!({
            "type": "presentation",
            "v": 1,
            "presentation": base64_encode(current.presentation())
        });
        let _ = enqueue_write(out_tx, Message::Text(frame.to_string().into())).await;
    }
    let (control_tx, mut control_rx) = mpsc::channel::<Value>(64);
    let mut control_worker = JoinSet::new();
    control_worker.spawn({
        let rt = rt.clone();
        let out_tx = out_tx.clone();
        async move {
            while let Some(frame) = control_rx.recv().await {
                if !serves(&rt, id, peer_id, generation) {
                    break;
                }
                if frame["rpc_reply"] == true {
                    // Only idle subscription acknowledgements go through
                    // this lane. An earlier notice must update the record
                    // before the waiting subscriber interprets its ACK.
                    handle_rpc_reply(&rt, id, generation, frame);
                    continue;
                }
                match str_field(&frame, "type") {
                    "credential" => handle_own_credential(&rt, &frame).await,
                    "presentation" => handle_presentation(&rt, id, generation, &frame).await,
                    "credential_bundle" => handle_bundle(&rt, &frame).await,
                    _ => {
                        if !handle_mesh_idle(&rt, &out_tx, id, frame).await {
                            break;
                        }
                    }
                }
            }
        }
    });
    // Receipts have no RPC id to reject when the remote-op pool is full.
    // Keep them ordered and independent of slow requests from any peer.
    let (receipt_tx, receipt_rx) = mpsc::channel::<Value>(RECEIPT_LANE);
    let mut receipt_overflow_logged = false;
    control_worker.spawn({
        // Made here, so that it counts what the lane holds also when the
        // connection goes before the worker has run.
        let mut lane = ReceiptLane {
            rt: rt.clone(),
            read: receipt_rx,
            in_hand: false,
        };
        async move {
            while let Some(frame) = lane.read.recv().await {
                lane.in_hand = true;
                #[cfg(test)]
                held::pass("receipt").await;
                if !serves(&lane.rt, id, peer_id, generation) {
                    break;
                }
                handle_mesh_receipt(&lane.rt, id, &frame).await;
                lane.in_hand = false;
            }
        }
    });
    let mut last_snapshot = String::new();
    let mut last_publish_ms = 0;
    let mut snapshot_oversize_logged = false;
    if live
        && !publish_snapshot(
            &rt,
            &writer,
            &mut last_snapshot,
            &mut last_publish_ms,
            &mut snapshot_oversize_logged,
        )
        .await
        && !superseded()
    {
        teardown(&rt, id, peer_id, &fp, generation, &mut rx);
        return;
    }
    let mut endpoint_tasks = JoinSet::new();
    // Set while the peer has been told of no listener because none was bound
    // yet, and one is still to be.
    let mut listener_untold = false;
    if live && (remote_ip.is_some() || configured_address.is_some()) {
        let rt_ep = rt.clone();
        let out_ep = out_tx.clone();
        let fp_ep = fp.clone();
        let peer_name_ep = sanitise_peer_name(&admitted.peer_name);
        let cfg_addr_ep = configured_address.clone();
        let remote_ip_str = remote_ip.map(|ip| ip.to_string());
        let bound = rt.state.lock().unwrap().mesh.bound;
        listener_untold = bound.is_none() && !rt.cfg.effective_mesh_listen().is_empty();
        let now_ep = rt.clock.now_ms();
        endpoint_tasks.spawn(async move {
            let state_dir = rt_ep.cfg.state_dir.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let initial_addrs: Vec<String> = cfg_addr_ep.into_iter().collect();
                let _ = super::peers::record_connected(
                    &state_dir,
                    &fp_ep,
                    &peer_name_ep,
                    remote_ip_str.as_deref(),
                    &initial_addrs,
                    "handshake",
                    now_ep,
                );
            })
            .await;
            tell_endpoints(&rt_ep, &out_ep, peer_id, generation, bound, local_ip).await;
        });
    }
    if live && admitted.kind == CredentialKind::Member && root_key_present(local.identity_dir()) {
        let rt = rt.clone();
        let local = local.clone();
        let admitted = admitted.clone();
        let out_tx = out_tx.clone();
        tokio::spawn(async move {
            issue_due_member(&rt, &local, &admitted, &out_tx).await;
        });
    }
    // Slow work can outlive its socket. This notification belongs to this
    // session only; a late failure must never close a replacement generation.
    let (dispatch_failed, mut dispatch_error) = mpsc::channel(1);
    // A send is queued for its target in the order this connection read it:
    // one worker takes the sends one at a time, up to the reply to each. As
    // a task of its own, a send could be overtaken on its way to that queue
    // by one read after it. That orders the sends of this connection among
    // themselves, and not against those of another connection of the same
    // device. The worker is dropped with the connection, at a point where
    // it waits, and a send is refused if its connection had ended when it
    // was last looked at. That look comes before the push to the queue and
    // is not one step with it: a send whose connection ends between the two
    // is still queued, and may then come after sends of the next connection.
    //
    // Each send comes with its place among the `SENDS_PENDING` of all
    // connections, which is free again once the worker has answered the
    // send, or once the worker is dropped with the send still waiting.
    let (send_tx, mut send_rx) =
        mpsc::channel::<(Value, tokio::sync::OwnedSemaphorePermit)>(SENDS_PENDING);
    control_worker.spawn({
        let rt = rt.clone();
        let out_tx = out_tx.clone();
        let deliveries = work.deliveries.clone();
        let dispatch_failed = dispatch_failed.clone();
        async move {
            while let Some((frame, _place)) = send_rx.recv().await {
                let sent = dispatch_frame(&rt, &out_tx, id, generation, &deliveries, frame);
                if let Err(error) = sent.await {
                    let _ = dispatch_failed.try_send(error);
                    // The connection closes for this error, and no send it
                    // read after the one that failed is queued: the worker
                    // takes no more, and is dropped with the connection and
                    // with what is left in its lane. It does not end here.
                    // The session would be told of that as well, and could
                    // act on it first: it would then go without the close
                    // frame that tells the peer why.
                    std::future::pending::<()>().await;
                }
            }
        }
    });
    let mut ping_deadline = rt
        .clock
        .now_ms()
        .saturating_add(PING_INTERVAL.as_millis() as u64);
    let mut pong_deadline: Option<u64> = None;
    let traffic = admitted.traffic.clone();
    // `Traffic::inbound` when the pong deadline was last set.
    let mut heard = 0;
    let mut ping_seq: u64 = 0;
    let mut inflight_ping: Option<(u64, std::time::Instant, u64)> = None;
    let mut rtt_probe_deadline: Option<u64> =
        (!rt.clock.is_manual()).then(|| rt.clock.now_ms().saturating_add(500));
    let mut snap_deadline = rt.clock.now_ms().saturating_add(SNAPSHOT_DEBOUNCE_MS);
    // Set once a newer connection of this device has the link. This one is
    // then only read, until its peer closes it or the grace period ends.
    let mut drain_until: Option<u64> = None;
    // `Traffic::inbound` when that was last set, and the latest it may be.
    let mut drain_heard = (0, 0);
    let mut reader = crate::wire::direct::DirectReader::default();
    loop {
        // Made before the state is looked at: it also completes for a wake
        // that comes between that look and the wait below.
        let woken = wake.notified();
        if listener_untold {
            let bound = rt.state.lock().unwrap().mesh.bound;
            if bound.is_some() {
                listener_untold = false;
                let rt = rt.clone();
                let out_tx = out_tx.clone();
                endpoint_tasks.spawn(async move {
                    tell_endpoints(&rt, &out_tx, peer_id, generation, bound, local_ip).await;
                });
            }
        }
        let now = rt.clock.now_ms();
        let woke = rt.state.lock().unwrap().mesh.wake_epoch;
        if woke != wake_epoch && drain_until.is_none() {
            // Ask now whether the link still is; do not assume either way.
            wake_epoch = woke;
            waking = true;
            pong_deadline = None;
            ping_deadline = now;
        }
        if drain_until.is_none() && stale_generation(&rt, peer_id, generation) {
            if !superseded() {
                let _ = out_tx.try_send(Message::Close(None));
                teardown(&rt, id, peer_id, &fp, generation, &mut rx);
                return;
            }
            // What this connection has not written goes to the one in use.
            release_inbox(&rt, id, generation, &mut rx, None);
            drain_until = Some(now.saturating_add(DRAIN_GRACE_MS));
            let read = admitted.traffic.inbound.load(std::sync::atomic::Ordering::Relaxed);
            drain_heard = (read, now.saturating_add(DRAIN_MOST_MS));
        }
        if drain_until.is_some_and(|until| now >= until) {
            let read = admitted.traffic.inbound.load(std::sync::atomic::Ordering::Relaxed);
            let (heard, most) = drain_heard;
            if (read != heard || admitted.traffic.sending()) && now < most {
                drain_until = Some(now.saturating_add(DRAIN_GRACE_MS).min(most));
                drain_heard = (read, most);
            }
        }
        if drain_until.is_some_and(|until| now >= until || !superseded()) {
            let _ = out_tx.try_send(Message::Close(None));
            teardown(&rt, id, peer_id, &fp, generation, &mut rx);
            return;
        }
        if drain_until.is_none()
            && write_receipts(&writer, id, &rx, ping_seq.wrapping_add(1))
                .await
                .is_err()
        {
            if superseded() {
                continue;
            }
            teardown(&rt, id, peer_id, &fp, generation, &mut rx);
            return;
        }
        if drain_until.is_none() && now >= snap_deadline {
            if !publish_snapshot(
                &rt,
                &writer,
                &mut last_snapshot,
                &mut last_publish_ms,
                &mut snapshot_oversize_logged,
            )
            .await
            {
                if superseded() {
                    continue;
                }
                teardown(&rt, id, peer_id, &fp, generation, &mut rx);
                return;
            }
            snap_deadline = now.saturating_add(SNAPSHOT_DEBOUNCE_MS);
            continue;
        }
        let expiry = {
            let state = rt.state.lock().unwrap();
            state.links.try_get(id).map_or(0, |link| {
                link.connection.peer_not_after.saturating_add(SKEW_MS)
            })
        };
        if now >= expiry {
            let _ = out_tx.try_send(Message::Close(None));
            teardown(&rt, id, peer_id, &fp, generation, &mut rx);
            return;
        }
        let until_expiry = Duration::from_millis(expiry.saturating_sub(now).max(1));
        let until_rtt_probe =
            rtt_probe_deadline.map(|at| Duration::from_millis(at.saturating_sub(now).max(1)));
        let until_snap = Duration::from_millis(snap_deadline.saturating_sub(now).max(1));
        let until_drained = Duration::from_millis(
            drain_until
                .map_or(0, |until| until.saturating_sub(now))
                .max(1),
        );
        tokio::select! {
            Some(error) = dispatch_error.recv() => {
                close_after_dispatch_error(out_tx, error).await;
                teardown(&rt, id, peer_id, &fp, generation, &mut rx);
                return;
            }
            _ = out_tx.closed() => {
                teardown(&rt, id, peer_id, &fp, generation, &mut rx);
                return;
            }
            _ = control_worker.join_next() => {
                teardown(&rt, id, peer_id, &fp, generation, &mut rx);
                return;
            }
            _ = woken => {
                snap_deadline = rt.clock.now_ms();
                continue;
            }
            _ = stop.changed() => {
                let _ = out_tx.try_send(Message::Close(None));
                teardown(&rt, id, peer_id, &fp, generation, &mut rx);
                return;
            }
            _ = rt.clock.sleep("intercom-mesh-expiry", until_expiry) => {
                let _ = out_tx.try_send(Message::Close(None));
                teardown(&rt, id, peer_id, &fp, generation, &mut rx);
                return;
            }
            _ = rt.clock.sleep("intercom-mesh-snapshot", until_snap), if drain_until.is_none() => {
                snap_deadline = rt.clock.now_ms();
                continue;
            }
            _ = rt.clock.sleep("intercom-mesh-drain", until_drained), if drain_until.is_some() => {}
            // The ping and pong waits are given their deadlines, not what
            // was left of them at `now`: a deadline that has passed is acted
            // on in this pass. Another branch can win the pass in which one
            // comes due (a snapshot is due every 250 ms); a wait of at least
            // 1 ms would then start again and, on a clock that moves in
            // steps, end a whole step late each time that happens.
            _ = rt.clock.sleep_until("intercom-mesh-pong", pong_deadline.unwrap_or(u64::MAX)), if pong_deadline.is_some() => {
                let now = rt.clock.now_ms();
                let read = traffic.inbound.load(Ordering::Relaxed);
                // The ping or its answer may still be on the way: behind a
                // frame of ours, or behind one of the peer's that is arriving.
                let waiting = read != heard
                    || traffic.writing.load(Ordering::Relaxed)
                    || !traffic.outflow.lock().unwrap().remaining().is_zero();
                let late = pong_deadline.is_some_and(|due| now > due.saturating_add(LATE_TICK_MS));
                if waiting || late {
                    heard = read;
                    pong_deadline = Some(now.saturating_add(PONG_WAIT_MS));
                    continue;
                }
                teardown(&rt, id, peer_id, &fp, generation, &mut rx);
                return;
            }
            _ = rt.clock.sleep_until("intercom-mesh-ping", ping_deadline), if pong_deadline.is_none() && drain_until.is_none() => {
                ping_seq = ping_seq.wrapping_add(1);
                let seq = ping_seq;
                if writer.send(Message::Ping(seq.to_be_bytes().to_vec().into())).await.is_err() {
                    if superseded() {
                        continue;
                    }
                    teardown(&rt, id, peer_id, &fp, generation, &mut rx);
                    return;
                }
                let sent_ms = rt.clock.now_ms();
                inflight_ping = Some((seq, std::time::Instant::now(), sent_ms));
                heard = traffic.inbound.load(Ordering::Relaxed);
                let wait = if std::mem::take(&mut waking) { WAKE_PONG_WAIT_MS } else { PONG_WAIT_MS };
                pong_deadline = Some(sent_ms.saturating_add(wait));
            }
            _ = rt.clock.sleep("intercom-mesh-rtt-probe", until_rtt_probe.unwrap_or(Duration::from_secs(365 * 86400))), if rtt_probe_deadline.is_some() && pong_deadline.is_none() && drain_until.is_none() => {
                ping_seq = ping_seq.wrapping_add(1);
                let seq = ping_seq;
                if writer.send(Message::Ping(seq.to_be_bytes().to_vec().into())).await.is_err() {
                    if superseded() {
                        continue;
                    }
                    teardown(&rt, id, peer_id, &fp, generation, &mut rx);
                    return;
                }
                let sent_ms = rt.clock.now_ms();
                inflight_ping = Some((seq, std::time::Instant::now(), sent_ms));
                rtt_probe_deadline = Some(sent_ms.saturating_add(10_000));
            }
            packet = rx.recv(), if drain_until.is_none() => {
                let Some(packet) = packet else {
                    teardown(&rt, id, peer_id, &fp, generation, &mut rx);
                    return;
                };
                // A newly registered local sender may send before the next
                // debounced snapshot. Publish its ownership before the send.
                if str_field(&packet.value, "type") == "send"
                    && !str_field(&packet.value, "reply_to").is_empty()
                    && !publish_snapshot(
                        &rt,
                        &writer,
                        &mut last_snapshot,
                        &mut last_publish_ms,
                        &mut snapshot_oversize_logged,
                    )
                    .await
                {
                    // The send has not been written; a replaced connection
                    // has already answered its caller.
                    if superseded() {
                        continue;
                    }
                    teardown(&rt, id, peer_id, &fp, generation, &mut rx);
                    return;
                }
                let receipt = (str_field(&packet.value, "type") == "receipt"
                    && on_wire(admitted.wire2, Message::Text(packet.value.to_string().into())).is_some())
                .then(|| packet.value.clone());
                if let Err(packet) = queue_packet(&writer, id, packet).await {
                    if !superseded() {
                        teardown_with_packet(&rt, id, peer_id, &fp, generation, &mut rx, Some(packet));
                        return;
                    }
                    release_inbox(&rt, id, generation, &mut rx, Some(packet));
                } else if let Some(receipt) = receipt {
                    // The peer has read it once it answers the next ping.
                    let mut state = rt.state.lock().unwrap();
                    state.mesh.receipts.wrote(id, generation, &receipt, ping_seq.wrapping_add(1));
                }
            }
            incoming = incoming.next() => {
                if stale_generation(&rt, peer_id, generation) && !superseded() {
                    let _ = out_tx.try_send(Message::Close(None));
                    teardown(&rt, id, peer_id, &fp, generation, &mut rx);
                    return;
                }
                // Whatever the peer sends proves it is there.
                if matches!(incoming, Some(Ok(_))) && pong_deadline.is_some() {
                    pong_deadline = Some(rt.clock.now_ms().saturating_add(PONG_WAIT_MS));
                }
                match incoming {
                    Some(Ok(Message::Ping(payload))) => {
                        // A replaced connection is not written; the socket
                        // layer has already queued the pong.
                        if writer.send(Message::Pong(payload)).await.is_err() && !superseded() {
                            teardown(&rt, id, peer_id, &fp, generation, &mut rx);
                            return;
                        }
                    }
                    Some(Ok(Message::Pong(payload))) => {
                        if payload.len() == 8 {
                            if let Some((seq, sent_at, sent_ms)) = inflight_ping {
                                let mut buf = [0u8; 8];
                                buf.copy_from_slice(&payload);
                                if u64::from_be_bytes(buf) == seq {
                                    let rtt = if rt.clock.is_manual() {
                                        rt.clock.now_ms().saturating_sub(sent_ms)
                                    } else {
                                        sent_at.elapsed().as_millis() as u64
                                    };
                                    inflight_ping = None;
                                    let since = traffic.since_ping.load(Ordering::Relaxed);
                                    traffic.outflow.lock().unwrap().confirm(since);
                                    if pong_deadline.is_some() {
                                        pong_deadline = None;
                                        ping_deadline = rt
                                            .clock
                                            .now_ms()
                                            .saturating_add(PING_INTERVAL.as_millis() as u64);
                                    }
                                    let mut state = rt.state.lock().unwrap();
                                    state.mesh.receipts.confirmed(id, generation, seq);
                                    if let Some(peer) = state
                                        .mesh
                                        .peers
                                        .iter_mut()
                                        .find(|peer| peer.fingerprint == fp && peer.state.starts_with("connected"))
                                    {
                                        peer.rtt_ms = Some(rtt);
                                    }
                                }
                            }
                        }
                    }
                    Some(Ok(message @ (Message::Text(_) | Message::Binary(_)))) => {
                        // Text on a v1 link, protobuf on a v2 link, and
                        // nothing else on either.
                        let greeting = admitted.wire2 && is_settings(&message);
                        let read = match message {
                            Message::Text(text) if !admitted.wire2 => {
                                serde_json::from_str::<Value>(&text).ok().map(Some)
                            }
                            Message::Binary(bytes) if admitted.wire2 => reader.read(&bytes).ok(),
                            _ => None,
                        };
                        let Some(read) = read else {
                            close_protocol(out_tx);
                            teardown(&rt, id, peer_id, &fp, generation, &mut rx);
                            return;
                        };
                        let Some(v) = read else {
                            // The greeting of a replaced connection may not have
                            // been read yet. It does not keep it open.
                            if greeting {
                                drain_heard.0 = admitted.traffic.inbound.load(std::sync::atomic::Ordering::Relaxed);
                            }
                            continue;
                        };
                        let kind = str_field(&v, "type");
                        let is_reply = v["rpc_reply"] == true;
                        let ordered = if is_reply {
                            kind == "idle_subscribe"
                        } else {
                            matches!(kind, "idle_subscribe" | "idle_cancel" | "idle_notice"
                                | "credential" | "presentation" | "credential_bundle")
                        };
                        if ordered {
                            if control_tx.try_send(v).is_err() {
                                let _ = out_tx.try_send(Message::Close(None));
                                teardown(&rt, id, peer_id, &fp, generation, &mut rx);
                                return;
                            }
                            continue;
                        }
                        if is_reply {
                            handle_rpc_reply(&rt, id, generation, v);
                            continue;
                        }
                        if kind == "receipt" {
                            if let Err(refused) = receipt_tx.try_send(v) {
                                // The peer takes it for read all the same,
                                // once its next ping is answered.
                                let full = matches!(refused, mpsc::error::TrySendError::Full(_));
                                count_dropped_receipts(&rt, |dropped| {
                                    if full {
                                        dropped.overflow += 1;
                                    } else {
                                        dropped.connection_ended += 1;
                                    }
                                });
                                if !receipt_overflow_logged {
                                    mesh_log("receipt queue full; dropping receipt and keeping link up");
                                    receipt_overflow_logged = true;
                                }
                            }
                            continue;
                        }
                        if kind == "mesh_endpoints" {
                            let rt_ep = rt.clone();
                            let fp_ep = fp.clone();
                            let peer_name_ep = rt
                                .state
                                .lock()
                                .unwrap()
                                .links
                                .try_get(id)
                                .map(|l| l.mesh_raw_name.clone())
                                .unwrap_or_default();
                            endpoint_tasks.spawn(async move {
                                handle_mesh_endpoints(&rt_ep, &fp_ep, &peer_name_ep, remote_ip, v).await;
                            });
                            continue;
                        }
                        if kind == "root_transfer" {
                            let rt_rt = rt.clone();
                            let out_rt = out_tx.clone();
                            endpoint_tasks.spawn(async move {
                                handle_root_transfer(&rt_rt, &out_rt, peer_id, v).await;
                            });
                            continue;
                        }
                        let _ = &mut endpoint_tasks;
                        let slow = matches!(
                            kind,
                            "send"
                                | "status"
                                | "workspace_list"
                                | "workspace_create"
                                | "workspace_close"
                                | "session_create"
                                | "session_close"
                                | "agent_prompt"
                                | "agent_keys"
                                | "agent_read"
                                | "agent_wait"
                        );
                        if slow {
                            let rpc_id = v["id"].clone();
                            let taken = if kind == "send" {
                                // In the order read, behind the sends before
                                // it, if the sends of all connections leave
                                // it a place.
                                work.sends
                                    .clone()
                                    .try_acquire_owned()
                                    .is_ok_and(|place| send_tx.try_send((v, place)).is_ok())
                            } else {
                                engine::spawn_remote_op(&mut work.ops.lock().unwrap(), {
                                    let rt = rt.clone();
                                    let out_tx = out_tx.clone();
                                    let deliveries = work.deliveries.clone();
                                    let dispatch_failed = dispatch_failed.clone();
                                    async move {
                                        if let Err(error) = dispatch_frame(&rt, &out_tx, id, generation, &deliveries, v).await {
                                            let _ = dispatch_failed.try_send(error);
                                        }
                                    }
                                })
                            };
                            if !taken && !rpc_id.is_null() && rpc_id.as_str() != Some("") {
                                let reply = json!({
                                    "type": "error",
                                    "id": rpc_id,
                                    "rpc_reply": true,
                                    "code": "unavailable",
                                    "message": "mesh operation capacity reached; retry later"
                                });
                                if enqueue_write(out_tx, Message::Text(reply.to_string().into())).await.is_err() {
                                    teardown(&rt, id, peer_id, &fp, generation, &mut rx);
                                    return;
                                }
                            }
                        } else if let Err(error) = dispatch_frame(
                            &rt,
                            out_tx,
                            id,
                            generation,
                            work.deliveries.as_ref(),
                            v,
                        ).await {
                            close_after_dispatch_error(out_tx, error).await;
                            teardown(&rt, id, peer_id, &fp, generation, &mut rx);
                            return;
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        teardown(&rt, id, peer_id, &fp, generation, &mut rx);
                        return;
                    }
                    Some(Ok(Message::Frame(_))) => {}
                }
            }
        }
    }
}

fn close_protocol(out: &mpsc::Sender<Message>) {
    let _ = out.try_send(Message::Close(Some(CloseFrame {
        code: CloseCode::Protocol,
        reason: "protocol error".into(),
    })));
}

enum DispatchError {
    Protocol,
    Write,
}

async fn close_after_dispatch_error(out: &mpsc::Sender<Message>, error: DispatchError) {
    match error {
        DispatchError::Protocol => close_protocol(out),
        DispatchError::Write => {
            // The queue may still be full after an RPC write times out.
            // Give the writer a short, bounded chance to flush the Close.
            let close = Message::Close(Some(CloseFrame {
                code: CloseCode::Error,
                reason: "write timeout".into(),
            }));
            let _ = tokio::time::timeout(CLOSE_FLUSH_TIMEOUT, out.send(close)).await;
        }
    }
}

struct SocketWriter<'a> {
    rt: &'a Shared,
    peer_id: [u8; 32],
    generation: u64,
    out: &'a mpsc::Sender<Message>,
    wake: &'a Notify,
    traffic: &'a Traffic,
    /// The writer marks requests as written, not the queue.
    wire2: bool,
}

impl SocketWriter<'_> {
    async fn reserve(&self) -> Result<mpsc::Permit<'_, Message>, ()> {
        let mut stop = self.rt.stop.subscribe();
        let reserve = self.out.reserve();
        tokio::pin!(reserve);
        // Room comes when the frame being written is done.
        let budget = WRITE_TIMEOUT
            + self.traffic.outflow.lock().unwrap().remaining()
            + self.traffic.stall_allowance();
        tokio::time::timeout(budget, async {
            loop {
                let changed = self.wake.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if *stop.borrow() || stale_generation(self.rt, self.peer_id, self.generation) {
                    return Err(());
                }
                tokio::select! {
                    biased;
                    _ = stop.changed() => return Err(()),
                    _ = &mut changed => continue,
                    permit = &mut reserve => return permit.map_err(|_| ()),
                }
            }
        })
        .await
        .map_err(|_| ())?
    }

    async fn send(&self, message: Message) -> Result<(), ()> {
        let permit = self.reserve().await?;
        let state = self.rt.state.lock().unwrap();
        if state
            .mesh
            .arbitration
            .get(&self.peer_id)
            .is_none_or(|row| row.generation != self.generation)
        {
            return Err(());
        }
        permit.send(message);
        Ok(())
    }
}

async fn queue_packet(
    writer: &SocketWriter<'_>,
    id: LinkId,
    packet: crate::intercom::Push,
) -> Result<(), crate::intercom::Push> {
    let Ok(permit) = writer.reserve().await else {
        return Err(packet);
    };
    let generation = writer.generation;
    let text = packet.value.to_string();
    let mut state = writer.rt.state.lock().unwrap();
    if state
        .mesh
        .arbitration
        .get(&writer.peer_id)
        .is_none_or(|row| row.generation != generation)
    {
        return Err(packet);
    }
    let Some(link) = state.links.try_get_mut(id) else {
        return Err(packet);
    };
    let connection = &mut link.connection;
    if connection.generation != generation || connection.writer.is_none() {
        return Err(packet);
    }
    let rpc_id = str_field(&packet.value, "id");
    if !rpc_id.is_empty() && packet.value["rpc_reply"] != true && !engine::is_control(&packet.value)
    {
        let key = (generation, rpc_id.to_string());
        // The caller may already have timed out/cancelled while this packet
        // waited in the session inbox. Don't write a settled request.
        if !connection.pending.contains_key(&key) {
            return Ok(());
        }
        if !writer.wire2 {
            connection.written.insert(key);
        }
    }
    // Sending through a reserved slot is synchronous. Keep it in the same
    // critical section as the written mark and generation check.
    permit.send(Message::Text(text.into()));
    Ok(())
}

/// Writes the receipts that wait for the device of this connection: those
/// made while it had none, those its inbox had no room for, and those an
/// earlier connection was handed without an answer from its peer
/// afterwards. Each is taken only once the socket has room for it. `ping`
/// is the next one this connection sends.
async fn write_receipts(
    writer: &SocketWriter<'_>,
    id: LinkId,
    inbox: &mpsc::Receiver<crate::intercom::Push>,
    ping: u64,
) -> Result<(), ()> {
    while writer.rt.state.lock().unwrap().receipt_waits(id) {
        let room = writer.reserve().await?;
        let mut state = writer.rt.state.lock().unwrap();
        // A receipt may have entered the inbox even while we waited for
        // socket space. Check under the same lock as handoff. Queue behind
        // it as slots open rather than overtaking it on the direct path.
        if !inbox.is_empty() {
            crate::intercom::link_rpc::hand_over_receipts(&mut state, id);
            break;
        }
        let Some(receipt) = state.take_receipt(id, writer.generation, None) else {
            break;
        };
        let message = Message::Text(receipt.to_string().into());
        // One this link cannot carry stays unwritten.
        if on_wire(writer.wire2, message.clone()).is_none() {
            mesh_log("a receipt has no v2 form; it is not written");
            continue;
        }
        room.send(message);
        let state = &mut state.mesh.receipts;
        state.wrote(id, writer.generation, &receipt, ping);
    }
    Ok(())
}

pub(in crate::intercom) fn note_local_sessions_changed(rt: &Shared) {
    rt.state.lock().unwrap().mesh.wake.notify_waiters();
}

async fn enqueue_write(out: &mpsc::Sender<Message>, message: Message) -> Result<(), ()> {
    tokio::time::timeout(WRITE_TIMEOUT, out.send(message))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}

async fn publish_snapshot(
    rt: &Shared,
    writer: &SocketWriter<'_>,
    last: &mut String,
    last_ms: &mut u64,
    oversize_logged: &mut bool,
) -> bool {
    let mut sessions: Vec<Value> = {
        rt.state
            .lock()
            .unwrap()
            .sessions
            .values()
            .map(|session| session.value.clone())
            .collect()
    };
    sessions.extend(rt.native.list().await);
    let rows = engine::snapshot_rows(sessions);
    let now = rt.clock.now_ms();
    let local = rt
        .state
        .lock()
        .unwrap()
        .mesh
        .live_identity
        .as_ref()
        .and_then(|slot| slot.read().ok().map(|id| id.clone()));
    let mut frame = json!({"type":"snapshot","machine_id":rt.machine,"sessions":rows});
    let endpoints = if let Some(local) = local {
        let rt = rt.clone();
        tokio::task::spawn_blocking(move || local.endpoint_manifest(&rt, now))
            .await
            .ok()
            .and_then(Result::ok)
            .flatten()
    } else {
        None
    };
    if let Some((member, signed)) = endpoints {
        frame["endpoints"] = json!({"member":member, "manifest":signed});
    }
    let encoded = frame.to_string();
    if encoded.len() > MAX_FRAME {
        if !*oversize_logged {
            mesh_log("snapshot exceeds 1 MiB; keeping previous");
            *oversize_logged = true;
        }
        return true;
    }
    if encoded == *last && now.saturating_sub(*last_ms) < SNAPSHOT_REFRESH_MS {
        return true;
    }
    if writer
        .send(Message::Text(encoded.clone().into()))
        .await
        .is_err()
    {
        return false;
    }
    *last = encoded;
    *last_ms = now;
    true
}

/// Tell the peer of a link where the listener of this machine takes
/// connections, the addresses it has on record for other devices, and which
/// device is the root if that is known. The peer adds what it is told to
/// what it has: it can be told again.
async fn tell_endpoints(
    rt: &Shared,
    out: &mpsc::Sender<Message>,
    peer_id: [u8; 32],
    generation: u64,
    bound: Option<super::net::Bound>,
    local_ip: Option<IpAddr>,
) {
    let state_dir = rt.cfg.state_dir.clone();
    let listen = rt.cfg.effective_mesh_listen().to_string();
    let (addrs, known) = tokio::task::spawn_blocking(move || {
        let addrs = super::net::advertised_addrs(&listen, bound);
        let revoked = registered(&state_dir.join("mesh")).revoked;
        let mut book = super::peers::load_peers(&state_dir);
        book.peers.retain(|peer| !revoked.contains(&peer.fingerprint));
        (addrs, gossip(book))
    })
    .await
    .unwrap_or_default();
    // The peer records this port with the address the link comes from,
    // which is the one it leaves this machine from.
    let listen_port = super::net::port_at(bound, local_ip).unwrap_or(0);
    let mut frame = json!({
        "type": "mesh_endpoints",
        "v": 1,
        "listen_port": listen_port,
        "addrs": addrs,
        "known": known,
    });
    {
        let state = rt.state.lock().unwrap();
        let local = state.mesh.live_identity.as_ref().and_then(|slot| slot.read().ok());
        let known_root = local.and_then(|local| {
            let own_fp = fingerprint(local.device_spki());
            state.mesh.known_root(local.root_spki(), &own_fp, rt.clock.now_ms())
        });
        if let (Some(_), Some(signed)) = (known_root, &state.mesh.root_device) {
            frame["root_device"] = json!(base64_encode(signed));
        }
    }
    if !stale_generation(rt, peer_id, generation) {
        let _ = out.try_send(Message::Text(frame.to_string().into()));
    }
}

/// What this device passes on about the others it knows: up to four
/// addresses each, without those that no other machine can use.
fn gossip(book: super::peers::PeerBook) -> Vec<Value> {
    let told = |p: super::peers::RecordedPeer| {
        let addrs: Vec<String> = p
            .addresses
            .into_iter()
            .map(|a| a.addr)
            .filter(|addr| super::net::usable_by_peers(addr))
            .take(4)
            .collect();
        json!({"fp": p.fingerprint, "name": p.name, "addrs": addrs})
    };
    book.peers.into_iter().take(32).map(told).collect()
}

fn valid_endpoint_addr(addr: &str, allow_loopback: bool) -> bool {
    if let Ok(sock) = addr.parse::<std::net::SocketAddr>() {
        return sock.port() != 0 && (allow_loopback || !sock.ip().is_loopback());
    }
    false
}

async fn handle_mesh_endpoints(
    rt: &Shared,
    peer_fp: &str,
    peer_name: &str,
    remote_ip: Option<IpAddr>,
    frame: Value,
) {
    if frame["v"].as_u64() != Some(1) {
        return;
    }
    // Older versions do not send this field. A statement that is not valid
    // is left out, and the rest of the frame counts all the same.
    if let Some(signed) = frame["root_device"].as_str().and_then(base64_decode) {
        keep_root_device(rt, signed);
    }
    let allow_loopback = remote_ip.is_some_and(|ip| ip.is_loopback());
    let listen_port = frame["listen_port"]
        .as_u64()
        .and_then(|p| u16::try_from(p).ok())
        .unwrap_or(0);
    let mut peer_addrs = Vec::new();
    if let (Some(ip), true) = (remote_ip, listen_port > 0) {
        if allow_loopback || !ip.is_loopback() {
            peer_addrs.push(super::net::format_host_port(ip, listen_port));
        }
    }
    if let Some(arr) = frame["addrs"].as_array() {
        for item in arr.iter().take(16) {
            if let Some(s) = item.as_str() {
                if valid_endpoint_addr(s, allow_loopback) && !peer_addrs.contains(&s.to_string()) {
                    peer_addrs.push(s.to_string());
                }
            }
        }
    }
    let mut gossip_rows: Vec<(String, String, Vec<String>)> = Vec::new();
    if let Some(known) = frame["known"].as_array() {
        for entry in known.iter().take(64) {
            let Some(kfp) = entry["fp"].as_str().filter(|s| identity::is_fingerprint(s)) else {
                continue;
            };
            let kname = sanitise_peer_name(entry["name"].as_str().unwrap_or(""));
            let mut kaddrs = Vec::new();
            if let Some(arr) = entry["addrs"].as_array() {
                for a in arr.iter().take(8) {
                    if let Some(s) = a.as_str() {
                        if valid_endpoint_addr(s, false) {
                            kaddrs.push(s.to_string());
                        }
                    }
                }
            }
            if !kaddrs.is_empty() {
                gossip_rows.push((kfp.to_ascii_lowercase(), kname, kaddrs));
            }
        }
    }
    let state_dir = rt.cfg.state_dir.clone();
    let now_ms = rt.clock.now_ms();
    let fp = peer_fp.to_string();
    let name = peer_name.to_string();
    let remote_ip_str = remote_ip.map(|ip| ip.to_string());
    let peers_wake = rt.state.lock().unwrap().mesh.peers_wake.clone();
    // The link can end while this is written, and this task ends with it.
    // The write is finished all the same, so it is the write that tells the
    // mesh loop: dialers are started for the addresses that are in the book.
    let _ = tokio::task::spawn_blocking(move || {
        let mut any = false;
        if !peer_addrs.is_empty() {
            let _ = super::peers::record_connected(
                &state_dir,
                &fp,
                &name,
                remote_ip_str.as_deref(),
                &peer_addrs,
                "handshake",
                now_ms,
            );
            any = true;
        }
        // The other machines are not told of a revocation and go on passing
        // the device on.
        let revoked = registered(&state_dir.join("mesh")).revoked;
        for (kfp, kname, kaddrs) in gossip_rows.into_iter().filter(|(kfp, ..)| !revoked.contains(kfp)) {
            for kaddr in kaddrs {
                let _ = super::peers::upsert_runtime_peer_addr(
                    &state_dir, &kfp, &kname, &kaddr, "gossip", now_ms,
                );
                any = true;
            }
        }
        if any {
            peers_wake.notify_one();
        }
    })
    .await;
}

fn handle_rpc_reply(rt: &Shared, id: LinkId, generation: u64, reply: Value) {
    let rpc_id = str_field(&reply, "id");
    if rpc_id.is_empty() {
        return;
    }
    let pending = rt
        .state
        .lock()
        .unwrap()
        .links
        .try_get_mut(id)
        .and_then(|link| link.connection.take_pending(generation, rpc_id));
    if let Some(tx) = pending {
        let _ = tx.send(reply);
    }
}

/// Take the identity on disk for the one this mesh runs under, with its
/// links as they are. `asked_by` is the device that handed this machine the
/// root key, when it became the root that way.
fn reload_live_identity_from_disk(
    rt: &Shared,
    dir: &Path,
    asked_by: Option<[u8; 32]>,
) -> Result<(), String> {
    let loaded = match load_mesh(dir) {
        MeshIdentity::Ready(loaded) => *loaded,
        MeshIdentity::Absent => return Err("mesh identity absent after update".into()),
        MeshIdentity::Corrupt(reason) => return Err(format!("mesh identity corrupt: {reason}")),
    };
    let is_root = loaded.root.is_some();
    let not_after = loaded.not_after;
    let kind = match loaded.kind {
        CredentialKind::First => "first".into(),
        CredentialKind::Member => "member".into(),
    };
    let renewal = renewal_due_at(loaded.presentation.as_bytes()).ok();
    let new_local = LocalIdentity::from_loaded(loaded);
    let stamp = identity::mesh_stamp(&rt.cfg.state_dir);
    let registry = is_root.then(|| RootAuthority::load(dir));
    #[cfg(feature = "test-clock")]
    let registry = registry.map(|read| {
        if test_fault("PI_FAMULUS_MESH_FAIL_REGISTRY_READ") {
            Err(identity::IdentityError::Io)
        } else {
            read
        }
    });
    let mut state = rt.state.lock().unwrap();
    let linked = if is_root {
        linked_devices(&state)
    } else {
        Vec::new()
    };
    if let Some(slot) = state.mesh.live_identity.as_ref() {
        if let Ok(mut guard) = slot.write() {
            *guard = new_local;
        }
    } else {
        state.mesh.live_identity = Some(Arc::new(std::sync::RwLock::new(new_local)));
    }
    state.mesh.is_root = is_root;
    state.mesh.local_not_after = Some(not_after);
    state.mesh.local_kind = Some(kind);
    state.mesh.renewal_due_at = renewal;
    state.mesh.stamp = stamp;
    state.mesh.wake.notify_waiters();
    // The links stay as they are. A machine that has just become the root
    // has named them after the newest credentials it holds, and goes by
    // the registry it was handed from here on.
    if let Some(Ok(root)) = &registry {
        name_devices_from_registry(&mut state, &root.list());
    }
    drop(state);
    // That registry may revoke a device this machine is linked to: only the
    // root knows of a revocation. The link of a device it revokes ends here,
    // as it does when a root takes a revocation. The link the registry came
    // over stays whatever the registry says: the answer to the root that
    // handed it over is still to be written on it. When the registry cannot
    // be read or asked, every link stays. A revocation that is not acted on
    // here is acted on when this root next takes a change of its registry.
    // A device that links from now on is admitted by a root.
    let mut revoked = Vec::new();
    let mut unasked = None;
    for (peer_id, spki) in linked {
        let asked = registry.as_ref().map(|read| {
            read.as_ref()
                .map_err(|error| *error)
                .and_then(|root| root.is_revoked(&spki))
        });
        match asked {
            Some(Ok(true)) if Some(peer_id) == asked_by => mesh_log(&format!(
                "the registry revokes {}, which handed it over with the root key: its link stays until the registry next changes",
                fingerprint(&spki)
            )),
            Some(Ok(true)) => revoked.push((peer_id, spki)),
            Some(Err(error)) => unasked = Some(error),
            _ => {}
        }
    }
    if let Some(error) = unasked {
        mesh_log(&format!("the new root could not ask its registry about the devices it is linked to, and keeps their links: {error}"));
    }
    end_revoked(rt, revoked);
    // Nor does a new root dial or list a device that registry revokes.
    let peers_wake = rt.state.lock().unwrap().mesh.peers_wake.clone();
    peers_wake.notify_one();
    Ok(())
}

pub(in crate::intercom) async fn transfer_root(
    rt: &Shared,
    target: &str,
) -> Result<(String, String), String> {
    let target = target.trim();
    if target.is_empty() {
        return Err("target peer is required".into());
    }
    let dir = {
        let state = rt.state.lock().unwrap();
        state
            .mesh
            .live_identity
            .as_ref()
            .and_then(|slot| {
                slot.read()
                    .ok()
                    .map(|local| local.identity_dir().to_path_buf())
            })
            .unwrap_or_else(|| rt.cfg.state_dir.join("mesh"))
    };
    if !root_key_present(&dir) {
        return Err("this machine is not the mesh root".into());
    }

    let (link_id, target_name, target_fp) = {
        let state = rt.state.lock().unwrap();
        let own_fp = state
            .mesh
            .live_identity
            .as_ref()
            .and_then(|slot| {
                slot.read()
                    .ok()
                    .map(|local| fingerprint(local.device_spki()))
            })
            .unwrap_or_default();
        if !own_fp.is_empty() && target.eq_ignore_ascii_case(&own_fp) {
            return Err("cannot transfer mesh root to this machine itself".into());
        }

        let connected: Vec<(LinkId, String, String, String, bool)> = state
            .mesh
            .arbitration
            .iter()
            .filter_map(|(peer_id, row)| {
                let link = state.links.try_get(row.id)?;
                if link.connection.writer.is_none() || link.connection.generation != row.generation
                {
                    return None;
                }
                let display = if !link.mesh_raw_name.is_empty() {
                    link.mesh_raw_name.clone()
                } else if !link.mesh_label.is_empty() {
                    link.mesh_label.clone()
                } else {
                    link.mesh_fingerprint.clone()
                };
                Some((
                    row.id,
                    display,
                    link.mesh_label.clone(),
                    link.mesh_fingerprint.clone(),
                    state.mesh.admitted_members.contains(peer_id),
                ))
            })
            .collect();

        let exact_fp: Vec<_> = connected
            .iter()
            .filter(|(_, _, _, fp, _)| fp.eq_ignore_ascii_case(target))
            .collect();
        let matched = if exact_fp.len() == 1 {
            exact_fp[0]
        } else {
            let by_name: Vec<_> = connected
                .iter()
                .filter(|(_, raw, label, _, _)| raw == target || label == target)
                .collect();
            if by_name.len() > 1 {
                return Err(format!(
                    "ambiguous target {target:?}; use fingerprint to disambiguate"
                ));
            }
            if by_name.len() == 1 {
                by_name[0]
            } else {
                let is_hex = target.bytes().all(|b| b.is_ascii_hexdigit());
                let lower = target.to_ascii_lowercase();
                let by_prefix: Vec<_> = if is_hex {
                    connected
                        .iter()
                        .filter(|(_, _, _, fp, _)| fp.starts_with(&lower))
                        .collect()
                } else {
                    Vec::new()
                };
                if by_prefix.len() > 1 {
                    return Err(format!(
                        "ambiguous fingerprint prefix {target:?}; provide more characters"
                    ));
                }
                if by_prefix.len() == 1 {
                    by_prefix[0]
                } else if (!rt.machine.is_empty() && target == rt.machine)
                    || (!own_fp.is_empty() && is_hex && own_fp.starts_with(&lower))
                {
                    return Err("cannot transfer mesh root to this machine itself".into());
                } else {
                    return Err(format!("target peer {target:?} is not connected"));
                }
            }
        };

        if !matched.4 {
            return Err(format!(
                "target peer {} ({}) is not an admitted mesh member",
                matched.1, matched.3
            ));
        }
        (matched.0, matched.1.clone(), matched.3.clone())
    };

    let transfer_guard = tokio::task::spawn_blocking({
        let dir = dir.clone();
        move || identity::begin_root_transfer(&dir).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("root transfer lock task failed: {e}"))??;

    let (pkcs8, registry_json) = tokio::task::spawn_blocking({
        let dir = dir.clone();
        let target_name = target_name.clone();
        let target_fp = target_fp.clone();
        move || {
            let auth = RootAuthority::load(&dir).map_err(|e| e.to_string())?;
            if !auth
                .list()
                .iter()
                .any(|member| identity::fingerprint(&member.spki) == target_fp)
            {
                return Err(format!(
                    "target peer {target_name} ({target_fp}) is no longer an authorized mesh member"
                ));
            }
            auth.export_root_raw().map_err(|e| e.to_string())
        }
    })
    .await
    .map_err(|e| format!("root export task failed: {e}"))??;

    let registry_val: Value = serde_json::from_slice(&registry_json)
        .map_err(|e| format!("invalid root registry json: {e}"))?;
    let req = json!({
        "type": "root_transfer",
        "v": 1,
        "root_pkcs8": identity::hex_encode(&pkcs8),
        "registry": registry_val,
    });

    let reply = crate::intercom::link_rpc::call_on_link(rt, link_id, req).await?;
    if str_field(&reply, "type") != "root_transfer_ack" || reply["v"] != 1 || reply["ok"] != true {
        let msg = reply["error"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("root transfer rejected by target");
        return Err(msg.to_string());
    }

    let now_ms = rt.clock.now_ms();
    let demote_res = tokio::task::spawn_blocking({
        let rt = rt.clone();
        let dir = dir.clone();
        move || {
            let gate = rt.state.lock().unwrap().mesh.identity_gate.clone();
            let _gate = gate.lock().unwrap();
            identity::demote_root_with_guard(
                &dir,
                &transfer_guard,
                now_ms,
                DEFAULT_MEMBER_VALIDITY_MS,
            )
            .map_err(|e| e.to_string())?;
            reload_live_identity_from_disk(&rt, &dir, None)
        }
    })
    .await
    .map_err(|e| format!("root demotion task failed: {e}"))?;
    demote_res?;

    Ok((target_name, target_fp))
}

async fn send_root_transfer_ack(
    out: &mpsc::Sender<Message>,
    rpc_id: Value,
    ok: bool,
    error: Option<&str>,
) {
    let mut ack = json!({
        "type": "root_transfer_ack",
        "v": 1,
        "id": rpc_id,
        "rpc_reply": true,
        "ok": ok,
    });
    if let Some(err) = error {
        ack["error"] = json!(err);
    }
    let _ = enqueue_write(out, Message::Text(ack.to_string().into())).await;
}

async fn handle_root_transfer(rt: &Shared, out: &mpsc::Sender<Message>, from: [u8; 32], v: Value) {
    let rpc_id = v["id"].clone();
    if v["v"] != 1 {
        send_root_transfer_ack(
            out,
            rpc_id,
            false,
            Some("unsupported root_transfer version"),
        )
        .await;
        return;
    }
    let Some(pkcs8) = v["root_pkcs8"].as_str().and_then(identity::hex_decode) else {
        send_root_transfer_ack(out, rpc_id, false, Some("invalid root_pkcs8 hex")).await;
        return;
    };
    let Some(registry) = v.get("registry").filter(|val| val.is_object()) else {
        send_root_transfer_ack(out, rpc_id, false, Some("missing or invalid registry")).await;
        return;
    };
    let Ok(registry_bytes) = serde_json::to_vec(registry) else {
        send_root_transfer_ack(out, rpc_id, false, Some("failed to encode registry")).await;
        return;
    };
    let dir = {
        let state = rt.state.lock().unwrap();
        state
            .mesh
            .live_identity
            .as_ref()
            .and_then(|slot| {
                slot.read()
                    .ok()
                    .map(|local| local.identity_dir().to_path_buf())
            })
            .unwrap_or_else(|| rt.cfg.state_dir.join("mesh"))
    };
    let now_ms = rt.clock.now_ms();
    let res = tokio::task::spawn_blocking({
        let rt = rt.clone();
        move || {
            let gate = rt.state.lock().unwrap().mesh.identity_gate.clone();
            let _gate = gate.lock().unwrap();
            identity::install_transferred_root(
                &dir,
                &pkcs8,
                &registry_bytes,
                now_ms,
                DEFAULT_MEMBER_VALIDITY_MS,
            )
            .map_err(|e| e.to_string())?;
            reload_live_identity_from_disk(&rt, &dir, Some(from))
        }
    })
    .await;
    match res {
        Ok(Ok(())) => {
            send_root_transfer_ack(out, rpc_id, true, None).await;
            state_root_device(rt).await;
        }
        Ok(Err(err)) => send_root_transfer_ack(out, rpc_id, false, Some(&err)).await,
        Err(err) => {
            send_root_transfer_ack(
                out,
                rpc_id,
                false,
                Some(&format!("install task failed: {err}")),
            )
            .await
        }
    }
}

async fn dispatch_frame(
    rt: &Shared,
    out: &mpsc::Sender<Message>,
    id: LinkId,
    generation: u64,
    deliveries: &engine::Lanes<engine::MeshDelivery>,
    v: Value,
) -> Result<(), DispatchError> {
    match str_field(&v, "type") {
        "snapshot" => {
            apply_snapshot(rt, id, generation, v);
            Ok(())
        }
        "send" => {
            let mut ack_gate = None;
            let ack = handle_mesh_send(rt, id, generation, &v, deliveries, &mut ack_gate).await;
            let protocol_error = ack["code"] == "protocol";
            enqueue_write(out, Message::Text(ack.to_string().into()))
                .await
                .map_err(|_| DispatchError::Write)?;
            if let Some(ack_ready) = ack_gate {
                let _ = ack_ready.send(());
            }
            if protocol_error {
                Err(DispatchError::Protocol)
            } else {
                Ok(())
            }
        }
        "status" | "workspace_list" | "workspace_create" | "workspace_close" | "session_create"
        | "session_close" | "agent_prompt" | "agent_keys" | "agent_read" | "agent_wait" => {
            handle_mesh_remote_op(rt, out, id, v).await
        }
        "error" => Ok(()),
        _ => Err(DispatchError::Protocol),
    }
}

fn mesh_peer_fingerprint(rt: &Shared, id: LinkId) -> String {
    let state = rt.state.lock().unwrap();
    state
        .links
        .try_get(id)
        .map(|link| fingerprint(&link.mesh_peer_spki))
        .unwrap_or_default()
}

async fn handle_mesh_idle(
    rt: &Shared,
    out: &mpsc::Sender<Message>,
    id: LinkId,
    mut v: Value,
) -> bool {
    let fp = mesh_peer_fingerprint(rt, id);
    if fp.is_empty() {
        return true;
    }
    v["origin_machine"] = json!(fp);
    if rt.idle_notice_unwatched(id, &v) {
        // The peer chooses the id and how often it sends one: the id is cut
        // and escaped, and the line is limited per peer.
        let label = rt
            .state
            .lock()
            .unwrap()
            .links
            .try_get(id)
            .map(|link| link.mesh_label.clone())
            .unwrap_or_default();
        log_refusal(
            rt,
            &format!("{label:?}"),
            &format!(
                "idle notice {:?} matches no watch",
                sanitise_peer_name(str_field(&v, "subscription_id"))
            ),
        );
    }
    let Some(mut reply) = rt.idle_wire_on(id, v).await else {
        return true;
    };
    if str_field(&reply, "id").is_empty() {
        return true;
    }
    reply["rpc_reply"] = json!(true);
    enqueue_write(out, Message::Text(reply.to_string().into()))
        .await
        .is_ok()
}

fn redact_status_report(mut report: Value) -> Value {
    if let Some(fields) = report.as_object_mut() {
        fields.remove("mcp_token_file");
        let leak: Vec<String> = fields
            .keys()
            .filter(|key| {
                let key = key.to_ascii_lowercase();
                key.contains("token")
                    || key.contains("presentation")
                    || key.contains("pk8")
                    || key.contains("credential")
                    || key.contains("secret")
            })
            .cloned()
            .collect();
        for key in leak {
            fields.remove(&key);
        }
    }
    report
}

async fn handle_mesh_remote_op(
    rt: &Shared,
    out: &mpsc::Sender<Message>,
    id: LinkId,
    mut v: Value,
) -> Result<(), DispatchError> {
    let fp = mesh_peer_fingerprint(rt, id);
    if fp.is_empty() {
        return Ok(());
    }
    v["origin_machine"] = json!(fp);
    let rpc_id = v["id"].clone();
    let kind = str_field(&v, "type").to_string();
    let mut response = if rt.cfg.remote_messages == "refuse" {
        json!({"type":"error","code":"refused","message":"cross-machine operation refused: remote_messages=refuse"})
    } else if kind == "status" {
        let report = redact_status_report(rt.status_report().await);
        json!({"type":"status","report":report})
    } else {
        let mut req = v.clone();
        req["op"] = json!(kind);
        req["machine"] = json!(rt.machine);
        req["to"] = if kind == "workspace_close" {
            v["workspace_id"].clone()
        } else {
            v["session_id"].clone()
        };
        req["workspace"] = v["workspace_id"].clone();
        match super::super::herdr::dispatch_relay(rt, &req).await {
            Ok(value) => value,
            Err(error) => json!({"type":"error","code":"unavailable","message":error}),
        }
    };
    response["id"] = rpc_id;
    response["rpc_reply"] = json!(true);
    if response.get("type").is_none() {
        response["type"] = json!(kind);
    }
    enqueue_write(out, Message::Text(response.to_string().into()))
        .await
        .map_err(|_| DispatchError::Write)
}

fn apply_snapshot(rt: &Shared, id: LinkId, generation: u64, v: Value) {
    let mut state = rt.state.lock().unwrap();
    let Some(link) = state.links.try_get(id) else {
        return;
    };
    let in_use = link.connection.generation == generation && link.connection.writer.is_some();
    // The peer publishes on the connection it admits first. If that one was
    // replaced, its snapshot stands until the one in use has published.
    if !in_use && (link.connection.draining != Some(generation) || link.connection.published) {
        return;
    }
    let label = link.mesh_label.clone();
    let fingerprint = link.mesh_fingerprint.clone();
    let now = rt.clock.now_ms();
    let root = state
        .mesh
        .live_identity
        .as_ref()
        .and_then(|slot| slot.read().ok().map(|local| local.root_spki().to_vec()));
    let signed_endpoints = root.and_then(|root| {
        use crate::relay::manifest;
        let bytes = manifest::strict_base64(v["endpoints"]["manifest"].as_str()?).ok()?;
        let doc = manifest::verify(
            &root,
            bytes,
            manifest::strict_base64(v["endpoints"]["member"].as_str()?).ok()?,
            now,
        )
        .ok()?;
        if doc.spki != link.mesh_peer_spki
            || doc.evidence.signer_credential.not_after_ms != link.connection.peer_not_after
        {
            return None;
        }
        let seq = doc.evidence.sequence;
        let digest = manifest::digest(&doc.evidence.signed_bytes);
        if link
            .connection
            .endpoint_snapshot
            .is_some_and(|(prior, hash)| seq < prior || (seq == prior && digest != hash))
        {
            return None;
        }
        Some((seq, digest, doc))
    });
    let local = state.sessions.keys().cloned().collect::<Vec<_>>();
    let sessions = v["sessions"].as_array().cloned().unwrap_or_default();
    let mut filtered: Vec<Value> = sessions
        .into_iter()
        .filter_map(|mut row| {
            if let Some(fields) = row.as_object_mut() {
                fields.retain(|key, _| !key.starts_with('_') && key != "pid");
            }
            let sid = str_field(&row, "id");
            if sid.is_empty() || !crate::intercom::valid_intercom_id(sid) {
                return None;
            }
            if sid.starts_with("webhook/")
                || row["harness"] == "webhook"
                || row.get("plaintext").is_some()
                || local.iter().any(|id| id == sid)
            {
                return None;
            }
            row["machine_id"] = json!(label);
            row["machine_name"] = json!(label);
            Some(row)
        })
        .collect();
    if let Some(link) = state.links.try_get_mut(id) {
        if v.get("endpoints").is_none() && link.connection.endpoint_snapshot.is_some() {
            // Idle subscription can publish a session-only snapshot. It
            // cannot revoke or extend the last signed endpoint snapshot.
            filtered.extend(
                link.connection
                    .directory
                    .iter()
                    .filter(|row| {
                        row["plaintext"] == true
                            && row["endpoint_expires_at_ms"]
                                .as_u64()
                                .is_some_and(|end| now < end)
                    })
                    .cloned(),
            );
        }
        if let Some((seq, hash, doc)) = signed_endpoints {
            link.connection.endpoint_snapshot = Some((seq, hash));
            filtered.extend(doc.rows().iter().filter_map(|row| {
                let endpoint = row.endpoint.as_ref()?;
                Some(
                    json!({"id":row.id,"name":row.name,"harness":"webhook","plaintext":true,
                    "owner_device":fingerprint,"endpoint_generation":endpoint.address.generation,
                    "endpoint_expires_at_ms":endpoint.expires_at_ms}),
                )
            }));
        }
        link.connection.directory = filtered;
        link.connection.published |= in_use;
    }
    restamp_mesh_labels(&mut state);
}

fn restamp_mesh_labels(state: &mut State) {
    let peers = state.links.mesh_identity_rows();
    for (id, raw, fp) in &peers {
        let same = peers.iter().filter(|(_, name, _)| name == raw).count();
        let label = if same > 1 && fp.len() >= 8 {
            format!("{raw}#{}", &fp[..8])
        } else {
            raw.clone()
        };
        let Some(link) = state.links.try_get_mut(*id) else {
            continue;
        };
        link.mesh_label = label.clone();
        for row in &mut link.connection.directory {
            row["machine_id"] = json!(label);
            row["machine_name"] = json!(label);
        }
    }
}

/// Where a test stops the work of a connection until it lets it go on: a
/// send before it is queued for its target, the worker of the receipt lane
/// with a receipt in hand. A test has its own thread, and so its own points.
#[cfg(test)]
mod held {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use tokio::sync::oneshot;

    type Waiting = (oneshot::Sender<()>, oneshot::Receiver<()>);

    thread_local! {
        static POINTS: RefCell<HashMap<String, Waiting>> = RefCell::default();
    }

    /// What a test keeps of a point it holds.
    pub(super) struct Held {
        reached: oneshot::Receiver<()>,
        go_on: oneshot::Sender<()>,
    }

    impl Held {
        /// Wait until the work has got to the point, where it stays.
        pub(super) async fn reached(&mut self) {
            tokio::time::timeout(std::time::Duration::from_secs(2), &mut self.reached)
                .await
                .expect("the work never got to the point a test holds")
                .unwrap();
        }

        /// Whether the work has got to the point once all that can run has
        /// run. Tokio's clock is stopped for the wait, so the wait ends as
        /// soon as the work is there, or else when nothing is left to run,
        /// and not after a time: work that can get to the point is seen
        /// there in whatever order the tasks ran. Not for a test that
        /// stops that clock itself, and not before `reached`, which a
        /// point seen here has no more to tell.
        pub(super) async fn reached_once_all_else_has_run(&mut self) -> bool {
            tokio::time::pause();
            let wait = std::time::Duration::from_millis(1);
            let reached = tokio::time::timeout(wait, &mut self.reached).await;
            tokio::time::resume();
            reached.is_ok()
        }

        /// Wait until the work that stays at the point is dropped there, as
        /// the worker of a connection is some time after the connection
        /// ended. What the work held is dropped with it, before this
        /// returns to a test on one thread.
        pub(super) async fn dropped(&mut self) {
            tokio::time::timeout(std::time::Duration::from_secs(2), self.go_on.closed())
                .await
                .expect("the work that a test holds at a point was never dropped");
        }

        pub(super) fn release(self) {
            let _ = self.go_on.send(());
        }
    }

    /// Hold the work that gets to `point` next.
    pub(super) fn hold(point: &str) -> Held {
        let (arrived, reached) = oneshot::channel();
        let (go_on, released) = oneshot::channel();
        POINTS.with(|points| {
            points
                .borrow_mut()
                .insert(point.into(), (arrived, released))
        });
        Held { reached, go_on }
    }

    /// The work is at `point`: it waits here while a test holds the point.
    pub(super) async fn pass(point: &str) {
        let waiting = POINTS.with(|points| points.borrow_mut().remove(point));
        if let Some((arrived, released)) = waiting {
            let _ = arrived.send(());
            let _ = released.await;
        }
    }
}

pub(in crate::intercom) async fn handle_mesh_send(
    rt: &Shared,
    id: LinkId,
    generation: u64,
    v: &Value,
    deliveries: &engine::Lanes<engine::MeshDelivery>,
    ack_gate: &mut Option<tokio::sync::oneshot::Sender<()>>,
) -> Value {
    let req_id = v["id"].clone();
    let mid = str_field(v, "message_id");
    let to = str_field(v, "to");
    let error = |code: &str, message: &str| {
        json!({
            "type": "error",
            "id": req_id,
            "rpc_reply": true,
            "code": code,
            "message": message
        })
    };
    if v.get("as").is_some() {
        return error(
            "refused",
            "mesh send cannot override sender identity with as",
        );
    }
    if rt.cfg.remote_messages == "refuse" {
        return error(
            "refused",
            "cross-machine operation refused: remote_messages=refuse",
        );
    }
    if mid.is_empty() || to.is_empty() {
        return error("protocol", "send requires message_id and to");
    }
    // The receipt carries the id back, and may be held for the sender.
    if mid.len() > super::super::replay::MESSAGE_ID_MAX {
        return error("protocol", "invalid device message");
    }
    let label = {
        let state = rt.state.lock().unwrap();
        let Some(link) = state.links.try_get(id) else {
            return error("unavailable", "originating link is unavailable");
        };
        if !link.connection.serves(generation) {
            return error("unavailable", "originating link changed");
        }
        link.mesh_label.clone()
    };
    let reply_to = str_field(v, "reply_to");
    if v.get("reply_to").is_some_and(|value| !value.is_string()) {
        return error("protocol", "reply_to must be a string");
    }
    if !reply_to.is_empty() {
        if !crate::intercom::valid_intercom_id(reply_to)
            || !["pi/", "claude/", "codex/"]
                .iter()
                .any(|kind| reply_to.starts_with(kind))
        {
            return error("protocol", "send has invalid reply_to");
        }
        let native_collision = rt
            .native
            .list()
            .await
            .iter()
            .any(|row| str_field(row, "id") == reply_to);
        let owned = {
            let state = rt.state.lock().unwrap();
            let mut claimed = false;
            let mut collision = state.sessions.contains_key(reply_to) || native_collision;
            for (link, row) in state.links.routed_directory_rows() {
                if str_field(&row, "id") == reply_to {
                    claimed |= link == id;
                    collision |= link != id;
                }
            }
            claimed && !collision
        };
        if !owned {
            return error("refused", "reply_to is not owned by the authenticated peer");
        }
    }
    if let Err(message) = crate::intercom::check_from_mode(str_field(v, "from_mode")) {
        return error("protocol", &message);
    }
    #[cfg(test)]
    held::pass(&format!("send {mid}")).await;
    // MD4 device frames never enter the legacy id-only cache. A partial
    // lifetime is passed to the strict parser so it is rejected uniformly.
    if v.get("created_at_ms").is_some() || v.get("expires_at_ms").is_some() {
        return super::super::replay::direct(rt, id, generation, v, deliveries).await;
    }
    // Direct plaintext endpoint routing uses in-memory dedup that is lost on
    // restart; receivers can deduplicate the stable X-Request-ID.
    if crate::intercom::endpoints::local(&rt.cfg, to).is_some() {
        if let Err(message) = rt
            .state
            .lock()
            .unwrap()
            .incoming
            .check_link_identity(mid, to, id)
        {
            return error("refused", &message);
        }
        let (ack_ready, webhook_ack) = tokio::sync::oneshot::channel();
        let delivery = engine::MeshDelivery {
            from_link: id,
            peer_label: label,
            replay: None,
            frame: json!({"to":to,"message_id":mid,"body":v["body"]}),
            webhook_ack: Some(webhook_ack),
        };
        if deliveries.push(to, delivery).is_err() {
            return error("unavailable", "delivery queue full");
        }
        *ack_gate = Some(ack_ready);
        return json!({
            "type": "send",
            "id": req_id,
            "rpc_reply": true,
            "message_id": mid,
            "status": "accepted",
            "last_hop": "unencrypted"
        });
    }
    error("protocol", "device message lifetime required")
}

async fn handle_mesh_receipt(rt: &Shared, id: LinkId, v: &Value) {
    let mid = str_field(v, "message_id");
    let reporter = str_field(v, "from");
    let status = str_field(v, "status");
    if super::super::deliveries::rank(status) == 0 {
        return;
    }
    let route = {
        let mut state = rt.state.lock().unwrap();
        state.prune_deliveries(rt.clock.now_ms());
        // The receipt path of a Claude session advances the delivery itself
        // and retries a final status the session did not take, so it has to
        // see what the filter for other senders drops. But not a repeat of
        // the status the delivery has, below `delivered`: it would tell the
        // session the same thing again.
        let below_delivered = super::super::deliveries::rank(status) < 3;
        state
            .messages
            .get(mid)
            .filter(|delivery| delivery.outbound_link == Some(id) && delivery.target == reporter)
            .filter(|delivery| {
                if delivery.origin.starts_with("claude/") {
                    delivery.status != status || !below_delivered
                } else {
                    delivery.status != status && !delivery.ignores(status, true)
                }
            })
            .map(|delivery| (delivery.origin.clone(), delivery.token.clone()))
    };
    let Some((origin, token)) = route else {
        return;
    };
    if origin.starts_with("claude/") {
        // The native receipt path owns its retry bookkeeping, including
        // clearing the in-flight flag if this deadline cancels the forward.
        if tokio::time::timeout(
            RECEIPT_PUSH_TIMEOUT,
            rt.receipt_with_reason(mid, reporter, status, str_field(v, "drop_reason")),
        )
        .await
        .is_err()
        {
            count_dropped_receipts(rt, |dropped| dropped.native_timeout += 1);
            log_refusal(rt, &format!("{id:?}"), "native receipt forward timed out");
        }
        return;
    }
    if origin.starts_with("pi/") {
        let written = tokio::time::timeout(
            RECEIPT_PUSH_TIMEOUT,
            rt.push(
                &origin,
                json!({"type":"receipt","from":reporter,"status":status,"message_id":mid}),
            ),
        )
        .await;
        if !matches!(written, Ok(Ok(()))) {
            count_dropped_receipts(rt, |dropped| dropped.local_write_failed += 1);
            log_refusal(
                rt,
                &format!("{id:?}"),
                "local receipt write failed; leaving status retryable",
            );
            return;
        }
    }
    // Pi requires a write ACK; CLI and Codex receipts are ledger-only.
    // Advance only on the same route if it was replaced meanwhile.
    if let Some(delivery) = rt
        .state
        .lock()
        .unwrap()
        .messages
        .get_mut(mid)
        .filter(|delivery| {
            Arc::ptr_eq(&delivery.token, &token) && delivery.outbound_link == Some(id)
        })
    {
        delivery.consider(status, true, rt.clock.now_ms());
    }
}

/// The link of the device with this fingerprint, whether or not the device
/// is linked now.
pub(in crate::intercom) fn device_link(fingerprint: &str) -> Option<LinkId> {
    Some(LinkId::Mesh(decode_hex(fingerprint).ok()?.try_into().ok()?))
}

/// A device's label as the other machines of its mesh show it.
pub(in crate::intercom) fn device_label(name: &str, device_spki: &[u8]) -> String {
    let name = sanitise_label(name);
    if name.is_empty() {
        fingerprint(device_spki)[..8].to_string()
    } else {
        name
    }
}

pub(super) fn sanitise_label(name: &str) -> String {
    sanitise_peer_name(name)
        .chars()
        .map(|ch| match ch {
            '@' | '#' => '-',
            c if c.is_whitespace() => '-',
            c => c,
        })
        .take(64)
        .collect()
}

fn stale_generation(rt: &Shared, peer_id: [u8; 32], generation: u64) -> bool {
    rt.state
        .lock()
        .unwrap()
        .mesh
        .arbitration
        .get(&peer_id)
        .is_none_or(|row| row.generation != generation)
}

fn teardown(
    rt: &Shared,
    id: LinkId,
    peer_id: [u8; 32],
    fp: &str,
    generation: u64,
    rx: &mut mpsc::Receiver<crate::intercom::Push>,
) {
    teardown_with_packet(rt, id, peer_id, fp, generation, rx, None);
}

#[cfg(test)]
thread_local! {
    // Run contenders at the first unlock after handing controls to a winner.
    static AFTER_CONTROL_HANDOFF: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const {
        std::cell::RefCell::new(None)
    };
}

fn teardown_with_packet(
    rt: &Shared,
    id: LinkId,
    peer_id: [u8; 32],
    fp: &str,
    generation: u64,
    rx: &mut mpsc::Receiver<crate::intercom::Push>,
    packet: Option<crate::intercom::Push>,
) {
    release_inbox(rt, id, generation, rx, packet);
    #[cfg(test)]
    AFTER_CONTROL_HANDOFF.with(|hook| {
        if let Some(run) = hook.take() {
            run();
        }
    });
    end_session(rt, id, peer_id, fp, generation);
}

/// Stop taking writes for this connection. The idle controls it has not
/// written go to the link's writer, or wait for the next one.
fn release_inbox(
    rt: &Shared,
    id: LinkId,
    generation: u64,
    rx: &mut mpsc::Receiver<crate::intercom::Push>,
    packet: Option<crate::intercom::Push>,
) {
    rx.close();
    let mut unsent = std::collections::VecDeque::new();
    if let Some(packet) = packet.filter(|packet| engine::is_control(&packet.value)) {
        unsent.push_back(packet.value);
    }
    while let Ok(frame) = rx.try_recv() {
        if engine::is_control(&frame.value) {
            unsent.push_back(frame.value);
        }
    }
    {
        let mut state = rt.state.lock().unwrap();
        if let Some(link) = state.links.try_get_mut(id) {
            if link.connection.generation == generation {
                link.connection.writer = None;
            }
            if !unsent.is_empty() {
                engine::park_controls(link, unsent);
            }
            // A winner without a writer is still draining, or has ended.
            // Neither it nor end_session may see a temporarily empty outbox.
            if let Some(writer) = link.connection.writer.as_ref() {
                while let Some(frame) = link.control_outbox.pop_front() {
                    if let Err(error) = writer.try_send(frame.into()) {
                        link.control_outbox.push_front(error.into_inner().value);
                        break;
                    }
                }
            }
        }
    }
}

fn end_session(rt: &Shared, id: LinkId, peer_id: [u8; 32], fp: &str, generation: u64) {
    end_session_in(&mut rt.state.lock().unwrap(), id, peer_id, fp, generation);
}

fn end_session_in(state: &mut State, id: LinkId, peer_id: [u8; 32], fp: &str, generation: u64) {
    settle_generation(state, id, generation);
    let current = state
        .mesh
        .arbitration
        .get(&peer_id)
        .map(|row| row.generation);
    if current != Some(generation) {
        state.mesh.wake.notify_waiters();
        return;
    }
    state.mesh.live_sockets = state.mesh.live_sockets.saturating_sub(1);
    state.mesh.arbitration.remove(&peer_id);
    state.mesh.admitted_members.remove(&peer_id);
    let keep = state.retains_mesh_link(id);
    state.links.clear_connection(id);
    if !keep {
        state.links.remove(id);
    }
    restamp_mesh_labels(state);
    state.mesh.mesh_links = state.links.mesh_count();
    links_ended(&mut state.mesh.peers, Some(fp));
    state.mesh.wake.notify_waiters();
}

/// The link of the device `fp` has ended, or every link has when no device is
/// named. The device may have several rows, and the linked one need not be
/// the first: a row that took its name later can stand ahead of it. Its other
/// addresses were on standby for this link, and are dialled again.
fn links_ended(peers: &mut [PeerLive], fp: Option<&str>) {
    for peer in peers
        .iter_mut()
        .filter(|peer| fp.is_none_or(|fp| peer.fingerprint == fp))
    {
        if peer.state.starts_with("connected") || peer.state == "standby" {
            peer.state = "disconnected".into();
        }
        peer.rtt_ms = None;
    }
}

async fn close_replaced(stream: &mut (impl Sink<Message> + Unpin)) {
    close_stream(stream, CloseCode::Normal, "replaced").await;
}

async fn close_stream(
    stream: &mut (impl Sink<Message> + Unpin),
    code: CloseCode,
    reason: &'static str,
) {
    let _ = tokio::time::timeout(
        WRITE_TIMEOUT,
        stream.send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        }))),
    )
    .await;
}

pub(super) fn sanitise_peer_name(name: &str) -> String {
    name.chars()
        .filter(|ch| !ch.is_control() && !is_format_char(*ch))
        .take(64)
        .collect()
}

fn is_format_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x00AD
            | 0x061C
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0xE0001
            | 0xE0020..=0xE007F
    )
}

fn log_refusal(rt: &Shared, ip: &str, message: &str) {
    let now = rt.clock.now_ms();
    {
        let mut state = rt.state.lock().unwrap();
        state
            .mesh
            .last_refusal
            .retain(|_, at| now.saturating_sub(*at) < REFUSAL_LOG_MS * 2);
        if state
            .mesh
            .last_refusal
            .get(ip)
            .is_some_and(|at| now.saturating_sub(*at) < REFUSAL_LOG_MS)
        {
            return;
        }
        state.mesh.last_refusal.insert(ip.to_string(), now);
    }
    mesh_log(&format!("{ip}: {message}"));
}

pub(super) fn mesh_log(message: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "intercom mesh: {message}");
}

#[cfg(test)]
mod tests {
use super::{sanitise_label, sanitise_peer_name, teardown, Shared};
    use crate::intercom::config::Config;
    use crate::intercom::link::LinkId;
    use crate::intercom::{Runtime, State};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[test]
    fn sanitise_strips_bidi_and_zero_width() {
        assert_eq!(sanitise_peer_name("ok\u{202E}bad\u{200B}"), "okbad");
        assert_eq!(sanitise_peer_name("plain"), "plain");
    }

    #[test]
    fn sanitise_label_replaces_at_hash_and_space() {
        assert_eq!(sanitise_label("castle#a1b2c3d4"), "castle-a1b2c3d4");
        assert_eq!(sanitise_label("x@y"), "x-y");
        assert_eq!(sanitise_label("a b"), "a-b");
    }

    // ── Peer rows ──────────────────────────────────────────────────────────

    fn row(address: &str, fingerprint: &str, state: &str) -> super::PeerLive {
        super::PeerLive {
            address: address.into(),
            fingerprint: fingerprint.into(),
            state: state.into(),
            ..super::PeerLive::default()
        }
    }

    /// `name state address` of every row, in the order `mesh status --json` lists them.
    fn rows(live: &super::MeshLive) -> Vec<String> {
        let name = |p: &super::PeerLive| {
            if p.name.is_empty() {
                "-".to_string()
            } else {
                p.name.clone()
            }
        };
        live.peers
            .iter()
            .map(|p| format!("{} {} {}", name(p), p.state, p.address))
            .collect()
    }

    fn bare(address: &str) -> crate::intercom::config::MeshPeer {
        crate::intercom::config::MeshPeer {
            address: address.into(),
            key: String::new(),
        }
    }

    #[test]
    fn a_dial_that_reaches_a_device_folds_the_bare_row_of_that_address() {
        // Two LAN beacons made bare rows; one of the addresses answers as minis.
        let mut live = super::MeshLive {
            peers: vec![
                row("192.168.50.197:7447", "", "connecting"),
                row("192.168.50.9:7447", "", "connecting"),
            ],
            ..Default::default()
        };
        super::attach_status(
            &mut live,
            Some("192.168.50.197:7447".into()),
            "f".repeat(64),
            "minis".into(),
            false,
            Some("connected-outbound"),
            Some("X25519"),
        );
        assert_eq!(
            rows(&live),
            [
                "- connecting 192.168.50.9:7447",
                "minis connected-outbound 192.168.50.197:7447"
            ],
            "the address that answered is minis' row; the one that never answered keeps its own"
        );
    }

    #[test]
    fn an_address_is_left_alone_only_while_the_link_of_its_device_runs_through_it() {
        let rt = runtime();
        let fp = "f".repeat(64);
        up(&rt);
        {
            let mut state = rt.state.lock().unwrap();
            state.links.insert(TEST_LINK).mesh_fingerprint = fp.clone();
            state.mesh.peers = vec![
                row("192.168.50.197:7447", "", "connecting"),
                row("192.168.50.9:7447", "", "connecting"),
            ];
            // minis answers at its LAN address.
            super::attach_status(
                &mut state.mesh,
                Some("192.168.50.197:7447".into()),
                fp.clone(),
                "minis".into(),
                false,
                Some("connected-outbound"),
                None,
            );
        }
        assert_eq!(
            super::active_peer_id(&rt, &bare("192.168.50.197:7447")),
            Some(TEST_PEER),
            "minis is linked through this address: it is not dialled a second time"
        );
        assert_eq!(
            super::active_peer_id(&rt, &bare("192.168.50.9:7447")),
            None,
            "no device answered here: it is dialled"
        );
        // Later the link of minis is one dialled at its Tailscale address.
        {
            let mut state = rt.state.lock().unwrap();
            super::attach_status(
                &mut state.mesh,
                Some("100.108.191.102:7447".into()),
                fp.clone(),
                "minis".into(),
                false,
                Some("connected-outbound"),
                None,
            );
            assert_eq!(
                rows(&state.mesh),
                [
                    "- connecting 192.168.50.9:7447",
                    "minis connected-outbound 100.108.191.102:7447"
                ]
            );
        }
        assert_eq!(
            super::active_peer_id(&rt, &bare("192.168.50.197:7447")),
            None,
            "the LAN address may have gone to another machine by now: it is dialled again"
        );
    }

    #[test]
    fn an_address_the_peer_book_lists_for_a_linked_device_is_not_dialled() {
        let rt = runtime();
        let fp = "f".repeat(64);
        up(&rt);
        {
            let mut state = rt.state.lock().unwrap();
            state.links.insert(TEST_LINK).mesh_fingerprint = fp.clone();
            state.mesh.peers = vec![row("100.108.191.102:7447", &fp, "connected-outbound")];
            // What the dial targets say: minis reported this address as its own.
            state
                .mesh
                .address_owner
                .insert("192.168.50.197:7447".into(), fp.clone());
        }
        assert_eq!(
            super::active_peer_id(&rt, &bare("192.168.50.197:7447")),
            Some(TEST_PEER)
        );
        rt.state.lock().unwrap().mesh.arbitration.clear();
        assert_eq!(
            super::active_peer_id(&rt, &bare("192.168.50.197:7447")),
            None,
            "minis is gone: its address is dialled again"
        );
    }

    #[test]
    fn a_link_that_ends_leaves_no_row_of_its_device_connected() {
        let rt = runtime();
        let fp = "f".repeat(64);
        up(&rt);
        {
            let mut state = rt.state.lock().unwrap();
            state.links.insert(TEST_LINK).mesh_fingerprint = fp.clone();
            // A row that took the name of minis later stands ahead of the one its link is on.
            state.mesh.peers = vec![
                super::PeerLive {
                    rtt_ms: Some(3),
                    ..row("192.168.50.197:7447", &fp, "backoff")
                },
                super::PeerLive {
                    rtt_ms: Some(3),
                    ..row("100.108.191.102:7447", &fp, "connected-inbound")
                },
                row("192.168.50.175:7447", &"e".repeat(64), "connected-outbound"),
            ];
        }
        super::end_session(&rt, TEST_LINK, TEST_PEER, &fp, 1);
        let state = rt.state.lock().unwrap();
        assert_eq!(
            rows(&state.mesh),
            [
                "- backoff 192.168.50.197:7447",
                "- disconnected 100.108.191.102:7447",
                "- connected-outbound 192.168.50.175:7447",
            ],
            "the row the link was on says so; another device's link is untouched"
        );
        assert!(
            state.mesh.peers[..2]
                .iter()
                .all(|peer| peer.rtt_ms.is_none()),
            "{:?}",
            state.mesh.peers
        );
    }

    #[test]
    fn rows_follow_the_link_in_use_not_a_replaced_connection_that_is_still_read() {
        // The device of the test link has two rows, and the one its link is
        // on is not the first.
        let replaced = || {
            let rt = runtime();
            let _open_request = replaced_link(&rt);
            rt.state.lock().unwrap().mesh.peers = vec![
                row("192.168.50.197:7447", "trusted", "standby"),
                row("100.108.191.102:7447", "trusted", "connected-inbound"),
            ];
            rt
        };
        let shown = |rt: &Shared| rows(&rt.state.lock().unwrap().mesh);
        let linked = [
            "- standby 192.168.50.197:7447",
            "- connected-inbound 100.108.191.102:7447",
        ];
        // No address is on standby for a link that has ended.
        let gone = [
            "- disconnected 192.168.50.197:7447",
            "- disconnected 100.108.191.102:7447",
        ];

        // The replaced connection ends first: the device is still linked.
        let rt = replaced();
        super::end_session(&rt, TEST_LINK, TEST_PEER, "trusted", 1);
        assert_eq!(
            shown(&rt),
            linked,
            "the end of a replaced connection is not the end of the link"
        );
        super::end_session(&rt, TEST_LINK, TEST_PEER, "trusted", 2);
        assert_eq!(shown(&rt), gone);

        // The link in use ends first: the device is gone from then on.
        let rt = replaced();
        super::end_session(&rt, TEST_LINK, TEST_PEER, "trusted", 2);
        assert_eq!(shown(&rt), gone);
        super::end_session(&rt, TEST_LINK, TEST_PEER, "trusted", 1);
        assert_eq!(shown(&rt), gone);
    }

    #[test]
    fn a_device_whose_configured_address_went_to_another_is_shown_as_unlinked() {
        let rt = runtime();
        let (minis, cube) = ("f".repeat(64), "e".repeat(64));
        up(&rt);
        {
            let mut state = rt.state.lock().unwrap();
            state.links.insert(TEST_LINK).mesh_fingerprint = minis.clone();
            // minis was reached at a configured name, and is linked from its side now.
            super::claim_configured_address(&mut state, TEST_LINK, "minis.example:7447".into());
            state.mesh.peers = vec![
                super::PeerLive {
                    configured: true,
                    name: "minis".into(),
                    ..row("minis.example:7447", &minis, "connected-inbound")
                },
                row("100.108.191.102:7447", &minis, "standby"),
            ];
            // A dial to the name is answered by cube: the link of minis ends with that.
            super::claim_configured_address(
                &mut state,
                LinkId::Mesh([8; 32]),
                "minis.example:7447".into(),
            );
            assert!(
                !state.mesh.arbitration.contains_key(&TEST_PEER),
                "the name leads to cube: minis is not linked"
            );
            assert_eq!(
                rows(&state.mesh),
                [
                    "minis disconnected minis.example:7447",
                    "- disconnected 100.108.191.102:7447"
                ],
                "no row shows a link to minis or stands by for one"
            );
            super::attach_status(
                &mut state.mesh,
                Some("minis.example:7447".into()),
                cube,
                "cube".into(),
                false,
                Some("connected-outbound"),
                None,
            );
        }
        // The other address of minis is dialled again, and nothing answers.
        super::dialling(&rt, "100.108.191.102:7447");
        super::dial_failed(
            &rt,
            "100.108.191.102:7447",
            "connect timed out".into(),
            30_000,
        );
        assert_eq!(
            rows(&rt.state.lock().unwrap().mesh),
            [
                "cube connected-outbound minis.example:7447",
                "- backoff 100.108.191.102:7447"
            ]
        );
    }

    /// A device lost its address to another of the same name, and its entry
    /// is kept for a control that is still to be written to it. The registry
    /// has it as a member under that name, and does not give the entry the
    /// name back.
    #[test]
    fn a_link_entry_that_lost_its_name_does_not_get_it_back_from_the_registry() {
        let rt = runtime();
        let mut state = rt.state.lock().unwrap();
        state.mesh.is_root = true;
        let members = [b"old".to_vec(), b"new".to_vec()].map(|spki| super::identity::MemberInfo {
            spki,
            name: "leaf".into(),
        });
        let [old, new] = [0, 1].map(|at| LinkId::Mesh(super::mesh_id(&members[at].spki)));
        for (id, member) in [old, new].into_iter().zip(&members) {
            super::claim_configured_address(&mut state, id, "leaf.example:7447".into());
            let link = state.links.insert(id);
            link.mesh_raw_name = "leaf".into();
            link.mesh_fingerprint = super::fingerprint(&member.spki);
            link.control_outbox
                .push_back(super::json!({"type": "idle_cancel"}));
            super::restamp_mesh_labels(&mut state);
        }
        assert_eq!(state.links.mesh_for_label("leaf"), Ok(Some(new)));

        let renamed = super::name_devices_from_registry(&mut state, &members);
        assert_eq!(state.links.mesh_for_label("leaf"), Ok(Some(new)));
        assert!(!renamed, "no device goes by another name");
        assert_eq!(state.links.try_get(old).unwrap().mesh_label, "");
    }

    #[test]
    fn no_row_shows_a_link_or_stands_by_for_one_once_the_mesh_has_stopped() {
        let shown_after = |stop: &dyn Fn(&Shared)| {
            let rt = runtime();
            up(&rt);
            rt.state.lock().unwrap().mesh.peers = vec![
                row("192.168.50.197:7447", "trusted", "connected-inbound"),
                row("100.108.191.102:7447", "trusted", "standby"),
                row("192.168.50.175:7447", &"e".repeat(64), "backoff"),
            ];
            stop(&rt);
            let shown = rows(&rt.state.lock().unwrap().mesh);
            shown
        };
        let unlinked = [
            "- disconnected 192.168.50.197:7447",
            "- disconnected 100.108.191.102:7447",
            "- backoff 192.168.50.175:7447",
        ];
        assert_eq!(
            shown_after(&super::reset_aborted_links),
            unlinked,
            "the mesh loop has ended"
        );
        assert_eq!(
            shown_after(&|rt| super::set_inactive(rt, "no mesh identity")),
            unlinked,
            "the mesh is inactive"
        );
    }

    #[test]
    fn a_dial_begun_as_the_device_links_does_not_turn_its_row_into_a_failure() {
        let rt = runtime();
        up(&rt);
        let failing = |address: &str| super::PeerLive {
            reason: "connect timed out".into(),
            retry_at_ms: Some(30_000),
            ..row(address, "trusted", "backoff")
        };
        // The dialers of three addresses of one device have looked: it is not linked.
        rt.state.lock().unwrap().mesh.peers = vec![
            failing("192.168.50.197:7447"),
            failing("100.108.191.102:7447"),
            failing("10.0.0.9:7447"),
        ];
        // The device links from its side before two of them have written anything.
        super::dialling(&rt, "10.0.0.9:7447");
        super::attach_status(
            &mut rt.state.lock().unwrap().mesh,
            None,
            "trusted".into(),
            "minis".into(),
            false,
            Some("connected-inbound"),
            None,
        );
        // All three dial, and nothing answers.
        for address in [
            "192.168.50.197:7447",
            "100.108.191.102:7447",
            "10.0.0.9:7447",
        ] {
            super::dialling(&rt, address);
            super::dial_failed(&rt, address, "Connection refused".into(), 1_188);
        }
        let state = rt.state.lock().unwrap();
        assert_eq!(
            rows(&state.mesh),
            [
                "minis connected-inbound 192.168.50.197:7447",
                "- standby 100.108.191.102:7447",
                "- standby 10.0.0.9:7447"
            ],
            "the device is linked: none of its addresses has failed or is waiting for a retry"
        );
        assert!(
            state
                .mesh
                .peers
                .iter()
                .all(|peer| peer.reason.is_empty() && peer.retry_at_ms.is_none()),
            "{:?}",
            state.mesh.peers
        );
    }

    #[test]
    fn an_address_goes_on_standby_only_while_its_device_is_linked() {
        let rt = runtime();
        let failing = || super::PeerLive {
            reason: "connect timed out".into(),
            retry_at_ms: Some(30_000),
            ..row("192.168.50.197:7447", "trusted", "backoff")
        };
        let shown = |rt: &Shared| {
            let state = rt.state.lock().unwrap();
            let row = &state.mesh.peers[0];
            (row.state.clone(), row.reason.clone(), row.retry_at_ms)
        };
        up(&rt);
        rt.state.lock().unwrap().mesh.peers = vec![failing()];
        super::stand_by(&rt, "192.168.50.197:7447", TEST_PEER);
        assert_eq!(shown(&rt), ("standby".to_string(), String::new(), None));

        // The link ended between the dialer's look and its write.
        rt.state.lock().unwrap().mesh.peers = vec![failing()];
        super::end_session(&rt, TEST_LINK, TEST_PEER, "trusted", 1);
        super::stand_by(&rt, "192.168.50.197:7447", TEST_PEER);
        assert_eq!(
            shown(&rt),
            (
                "backoff".to_string(),
                "connect timed out".to_string(),
                Some(30_000)
            )
        );
    }

    // A connection that is closed already: nothing can be written to it.
    struct ClosedSocket;

    impl futures_util::Stream for ClosedSocket {
        type Item = Result<super::Message, tokio_tungstenite::tungstenite::Error>;
        fn poll_next(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            std::task::Poll::Ready(None)
        }
    }

    impl futures_util::Sink<super::Message> for ClosedSocket {
        type Error = tokio_tungstenite::tungstenite::Error;
        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Err(tokio_tungstenite::tungstenite::Error::ConnectionClosed))
        }
        fn start_send(
            self: std::pin::Pin<&mut Self>,
            _: super::Message,
        ) -> Result<(), Self::Error> {
            Err(tokio_tungstenite::tungstenite::Error::ConnectionClosed)
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            self.poll_ready(cx)
        }
        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            self.poll_ready(cx)
        }
    }

    #[tokio::test]
    async fn a_renewal_says_whether_the_member_got_its_new_credential() {
        let (rt, local, temp) = root_runtime();
        let peer = first_member(&rt, &temp);
        let spki = peer.device.spki();
        let credential = super::RootAuthority::load(local.identity_dir())
            .unwrap()
            .admit_first(
                peer.presentation.as_bytes(),
                spki,
                rt.clock.now_ms(),
                60_000,
            )
            .unwrap();
        let admitted = super::super::handshake::Admitted {
            traffic: Default::default(),
            peer_spki: spki.to_vec(),
            peer_name: "peer".into(),
            kind: super::CredentialKind::Member,
            credential_not_after: u64::MAX,
            direction: super::Direction::Inbound,
            renewal_only: true,
            presented: credential.as_bytes().to_vec(),
            wire2: false,
            tls_kx: String::new(),
        };
        let credentials = |socket: &RenewalSocket| {
            socket
                .sent
                .iter()
                .filter(|frame| {
                    frame
                        .to_text()
                        .is_ok_and(|text| text.contains("credential"))
                })
                .count()
        };

        let mut socket = RenewalSocket::default();
        assert_eq!(
            super::send_renewal_credential(&rt, &local, &admitted, &mut socket).await,
            Ok(())
        );
        assert_eq!(credentials(&socket), 1);

        // The connection is gone before the credential can be written to it.
        let sent = super::send_renewal_credential(&rt, &local, &admitted, &mut ClosedSocket).await;
        assert_eq!(
            sent,
            Err("the new credential could not be sent to it".to_string())
        );

        // A root transfer is in progress: the registry is read-only.
        let transfer = super::identity::begin_root_transfer(local.identity_dir()).unwrap();
        let mut socket = RenewalSocket::default();
        let refused = super::send_renewal_credential(&rt, &local, &admitted, &mut socket).await;
        assert_eq!(
            refused,
            Err(super::identity::IdentityError::TransferInProgress.to_string())
        );
        assert_eq!(
            credentials(&socket),
            0,
            "nothing was issued, so nothing is sent: {:?}",
            socket.sent
        );
        drop(transfer);

        // Once the transfer is over the member is renewed again.
        let mut socket = RenewalSocket::default();
        assert_eq!(
            super::send_renewal_credential(&rt, &local, &admitted, &mut socket).await,
            Ok(())
        );
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn a_new_connection_of_a_device_is_shown_on_the_row_its_link_was_on() {
        let minis = "f".repeat(64);
        // A row that took the name of minis later stands ahead of the one
        // its link is on.
        let before = |linked: &str| super::MeshLive {
            peers: vec![
                row("192.168.50.197:7447", &minis, "backoff"),
                super::PeerLive {
                    tls_kx: "X25519".into(),
                    ..row("100.108.191.102:7447", &minis, linked)
                },
            ],
            ..Default::default()
        };
        let connected = |live: &super::MeshLive| -> Vec<String> {
            let shown = |p: &super::PeerLive| format!("{} {} kx={}", p.state, p.address, p.tls_kx);
            live.peers
                .iter()
                .filter(|p| p.state.starts_with("connected"))
                .map(shown)
                .collect()
        };

        // minis connects from its side, and that connection replaces the link.
        let mut live = before("connected-outbound");
        super::attach_status(
            &mut live,
            None,
            minis.clone(),
            "minis".into(),
            false,
            Some("connected-inbound"),
            Some("X25519MLKEM768"),
        );
        assert_eq!(
            connected(&live),
            ["connected-inbound 100.108.191.102:7447 kx=X25519MLKEM768"],
            "one row shows the link of minis: {:?}",
            rows(&live)
        );

        // This machine dials minis and the tie-break refuses the dial: the
        // link in use stays, and what its row says of it.
        let mut live = before("connected-inbound");
        super::attach_status(
            &mut live,
            Some("192.168.50.197:7447".into()),
            minis.clone(),
            "minis".into(),
            false,
            Some("connected-inbound"),
            None,
        );
        assert_eq!(
            connected(&live),
            ["connected-inbound 192.168.50.197:7447 kx=X25519"],
            "{:?}",
            rows(&live)
        );
        assert_eq!(live.peers.len(), 1, "{:?}", rows(&live));
    }

    #[tokio::test]
    async fn a_ping_time_goes_to_the_row_the_link_is_on() {
        let (rt, local, temp) = root_runtime();
        up(&rt);
        // The fixture link's device is "trusted"; a row named for it later
        // stands ahead of the one its link is on.
        rt.state.lock().unwrap().mesh.peers = vec![
            row("192.168.50.197:7447", "trusted", "standby"),
            row("100.108.191.102:7447", "trusted", "connected-inbound"),
        ];
        let work = new_work(&rt);
        let (in_tx, in_rx) = tokio::sync::mpsc::channel(8);
        let incoming = Box::pin(futures_util::stream::unfold(in_rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        }));
        let (driver, mut outgoing) = drive_test_socket(&rt, local, work, incoming);
        let ping = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let super::Message::Ping(payload) =
                    outgoing.recv().await.expect("socket closed before ping")
                {
                    return payload;
                }
            }
        })
        .await
        .expect("no ping was sent");
        in_tx.send(Ok(super::Message::Pong(ping))).await.unwrap();
        let measured = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let rtt: Vec<bool> = rt
                    .state
                    .lock()
                    .unwrap()
                    .mesh
                    .peers
                    .iter()
                    .map(|peer| peer.rtt_ms.is_some())
                    .collect();
                if rtt.contains(&true) {
                    return rtt;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("no ping time was recorded");
        assert_eq!(
            measured,
            [false, true],
            "the linked row has the ping time, the standby row has none"
        );
        driver.abort();
        let _ = driver.await;
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn a_bare_row_joins_the_device_the_peer_book_names_for_its_address() {
        let (rt, local, temp) = root_runtime();
        let work = new_work(&rt);
        let mut dialers = std::collections::HashMap::new();
        let castle = "c".repeat(64);
        let named = |rt: &Shared| -> Vec<String> {
            let state = rt.state.lock().unwrap();
            state
                .mesh
                .peers
                .iter()
                .map(|p| {
                    format!(
                        "{} {}",
                        if p.name.is_empty() { "-" } else { &p.name },
                        p.address
                    )
                })
                .collect()
        };
        // A LAN beacon: an address, and no word of whose it is.
        super::super::peers::upsert_peer_addr(&temp, "", "", "127.0.0.1:1", "lan", 1).unwrap();
        super::sync_dynamic_dialers(&rt, &local, &[], "", &work, &mut dialers);
        assert_eq!(named(&rt), ["- 127.0.0.1:1"]);
        // castle is then heard of at that address and at one more.
        for address in ["127.0.0.1:2", "127.0.0.1:1"] {
            super::super::peers::upsert_peer_addr(&temp, &castle, "castle", address, "gossip", 2)
                .unwrap();
        }
        super::sync_dynamic_dialers(&rt, &local, &[], "", &work, &mut dialers);
        let mut listed = named(&rt);
        listed.sort();
        assert_eq!(
            listed,
            ["castle 127.0.0.1:1", "castle 127.0.0.1:2"],
            "both addresses are castle's rows now"
        );
        assert_eq!(
            rt.state
                .lock()
                .unwrap()
                .mesh
                .peers
                .iter()
                .filter(|p| p.fingerprint == castle)
                .count(),
            2,
            "and carry its fingerprint"
        );
        for (_, task) in dialers {
            task.abort();
        }
        std::fs::remove_dir_all(temp).unwrap();
    }

    /// A machine that lost its identity joined again under its name: the root
    /// has both devices on record, at one address they share and at one that
    /// only the former identity has.
    #[tokio::test]
    async fn a_revoked_device_is_no_longer_dialled_or_listed_and_gossip_does_not_bring_it_back() {
        use super::super::peers::{load_peers, PeerAddressRecord, PeerBook, RecordedPeer};
        let (rt, local, temp) = root_runtime();
        let work = new_work(&rt);
        let (gone, back) = ("a".repeat(64), "b".repeat(64));
        let at = |addr: &str, seen| PeerAddressRecord { addr: addr.into(), source: "handshake".into(), last_seen_ms: seen };
        let twin = |fp: &str, addresses| RecordedPeer {
            fingerprint: fp.into(),
            name: "twin".into(),
            addresses,
            last_connected_ms: None,
            last_ip: None,
            paused: false,
        };
        let book = PeerBook {
            version: 1,
            peers: vec![
                twin(&gone, vec![at("127.0.0.1:1", 1), at("127.0.0.1:2", 1)]),
                twin(&back, vec![at("127.0.0.1:1", 2)]),
            ],
        };
        std::fs::write(temp.join("mesh/mesh-peers.json"), serde_json::to_vec(&book).unwrap()).unwrap();
        rt.state.lock().unwrap().mesh.stamp = super::mesh_dir_stamp(local.identity_dir());
        rt.state.lock().unwrap().mesh.is_root = true;
        rt.state.lock().unwrap().mesh.live_identity = Some(Arc::new(std::sync::RwLock::new(local.clone())));
        let mut dialers = std::collections::HashMap::new();
        super::sync_dynamic_dialers(&rt, &local, &[], "", &work, &mut dialers);
        let listed = || {
            let state = rt.state.lock().unwrap();
            let mut rows: Vec<_> = state.mesh.peers.iter().map(|p| (p.address.clone(), p.fingerprint.clone())).collect();
            rows.sort();
            rows
        };
        assert_eq!(listed(), [("127.0.0.1:1".to_string(), gone.clone()), ("127.0.0.1:2".to_string(), gone.clone())]);

        super::super::commands::revoke(&rt.cfg, Some(&gone), None).unwrap();
        assert!(load_peers(&temp).peers.iter().all(|p| p.fingerprint == back), "its record is forgotten");
        let wake = rt.state.lock().unwrap().mesh.peers_wake.clone();
        assert!(super::take_registry_change(&rt).await);
        assert!(
            tokio::time::timeout(Duration::from_secs(10), wake.notified()).await.is_ok(),
            "the mesh loop is told"
        );
        // A member that was not told of the revocation passes the device on.
        let frame = super::json!({"type": "mesh_endpoints", "v": 1, "listen_port": 0, "addrs": [],
            "known": [{"fp": gone, "name": "twin", "addrs": ["10.255.255.1:1"]}]});
        super::handle_mesh_endpoints(&rt, &back, "twin", None, frame).await;
        assert!(load_peers(&temp).peers.iter().all(|p| p.fingerprint == back), "nor is it recorded again");
        // Nor is it dialled when a book of an earlier version still has it.
        std::fs::write(temp.join("mesh/mesh-peers.json"), serde_json::to_vec(&book).unwrap()).unwrap();

        super::sync_dynamic_dialers(&rt, &local, &[], "", &work, &mut dialers);
        assert_eq!(listed(), [("127.0.0.1:1".to_string(), back.clone())]);
        let dialled: Vec<_> = dialers.iter().map(|(addr, dialer)| (addr.as_str(), dialer.key.as_str())).collect();
        assert_eq!(dialled, [("127.0.0.1:1", back.as_str())], "the shared address is dialled for the other device");
        for (_, task) in dialers {
            task.abort();
        }
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn a_link_puts_the_other_addresses_of_its_device_on_standby_at_once() {
        let (minis, cube) = ("f".repeat(64), "e".repeat(64));
        let failing = |address: &str, fp: &str| super::PeerLive {
            reason: "connect timed out".into(),
            retry_at_ms: Some(30_000),
            ..row(address, fp, "backoff")
        };
        let mut live = super::MeshLive {
            peers: vec![
                failing("192.168.50.197:7447", &minis),
                row("100.108.191.102:7447", &minis, "connecting"),
                // Reached this machine itself: its dialer has stopped for good.
                row("172.17.0.1:7447", &minis, "self"),
                failing("192.168.50.175:7447", &cube),
            ],
            ..Default::default()
        };
        // minis connects from its side.
        super::attach_status(
            &mut live,
            None,
            minis,
            "minis".into(),
            false,
            Some("connected-inbound"),
            Some("X25519"),
        );
        assert_eq!(
            rows(&live),
            [
                "minis connected-inbound 192.168.50.197:7447",
                "- standby 100.108.191.102:7447",
                "- self 172.17.0.1:7447",
                "- backoff 192.168.50.175:7447",
            ]
        );
        assert!(
            live.peers[..2]
                .iter()
                .all(|p| p.reason.is_empty() && p.retry_at_ms.is_none()),
            "{:?}",
            live.peers
        );
    }

    #[test]
    fn gossip_leaves_out_addresses_no_other_machine_can_use() {
        // castle runs an older version and still advertises its proxy TUN.
        let addresses = [
            "198.18.0.1:7447",
            "192.168.50.5:7447",
            "100.86.59.51:7447",
            "192.168.50.248:7447",
            "[fd7a::3b33]:7447",
            "10.0.0.9:7447",
        ]
        .iter()
        .map(|addr| super::super::peers::PeerAddressRecord {
            addr: (*addr).into(),
            source: "handshake".into(),
            last_seen_ms: 1,
        })
        .collect();
        let castle = super::super::peers::RecordedPeer {
            fingerprint: "c".repeat(64),
            name: "castle".into(),
            addresses,
            last_connected_ms: None,
            last_ip: None,
            paused: false,
        };
        let told = super::gossip(super::super::peers::PeerBook {
            version: 1,
            peers: vec![castle],
        });
        assert_eq!(
            told[0]["addrs"],
            super::json!([
                "192.168.50.5:7447",
                "100.86.59.51:7447",
                "192.168.50.248:7447",
                "[fd7a::3b33]:7447"
            ]),
            "the next four addresses, without the one in 198.18.0.0/15"
        );
    }

    /// Run the dialer of `address`, pinned to `key`, until `settled` accepts
    /// the row of that address, and return that row.
    async fn dialled_row(
        rt: &Shared,
        local: &Arc<super::LocalIdentity>,
        address: &str,
        key: &str,
        settled: impl Fn(&super::PeerLive) -> bool,
    ) -> super::PeerLive {
        let peer = crate::intercom::config::MeshPeer {
            address: address.into(),
            key: key.into(),
        };
        let dialer = tokio::spawn(super::dialer_loop(
            rt.clone(),
            local.clone(),
            peer,
            new_work(rt),
        ));
        // Windows takes about two seconds to report a refused connection.
        let found = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let row = rt
                    .state
                    .lock()
                    .unwrap()
                    .mesh
                    .peers
                    .iter()
                    .find(|p| p.address == address)
                    .cloned();
                if row.as_ref().is_some_and(&settled) {
                    return row.unwrap();
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        dialer.abort();
        found.unwrap_or_else(|_| {
            panic!(
                "the row of {address} never settled: {:?}",
                rows(&rt.state.lock().unwrap().mesh)
            )
        })
    }

    #[tokio::test]
    async fn a_failing_dial_shows_backoff_and_its_reason_whatever_the_source_of_the_address() {
        let (rt, local, temp) = root_runtime();
        let castle = "c".repeat(64);
        // Not from the configuration: one recorded for castle, one heard in a beacon.
        rt.state.lock().unwrap().mesh.peers = vec![
            row("127.0.0.1:1", &castle, "connecting"),
            row("127.0.0.1:2", "", "connecting"),
        ];
        for (address, key) in [("127.0.0.1:1", castle.as_str()), ("127.0.0.1:2", "")] {
            let shown =
                dialled_row(&rt, &local, address, key, |row| row.state != "connecting").await;
            assert_eq!(shown.state, "backoff", "{shown:?}");
            assert!(
                shown.reason.contains("refused"),
                "the row says why the dial failed: {shown:?}"
            );
            assert!(
                shown.retry_at_ms.is_some(),
                "and when it is tried again: {shown:?}"
            );
        }
        std::fs::remove_dir_all(temp).unwrap();
    }

    /// An entry of `mesh.peers` whose key is this machine's own is left out,
    /// and its address may be dialled for a device that the peer book
    /// records there. The entry does not make that link a pinned one.
    #[test]
    fn an_entry_with_this_machines_own_key_pins_no_link_to_its_address() {
        let spki = |byte: &str| format!("302a300506032b6570032100{}", byte.repeat(32));
        let (own, castle) = (spki("6b"), spki("5a"));
        let fp = |spki: &str| super::fingerprint(&super::decode_hex(spki).unwrap());
        let at = |key: &str| {
            vec![crate::intercom::config::MeshPeer {
                address: "10.0.0.1:7447".into(),
                key: key.into(),
            }]
        };
        let pinned = |key: &str, dialled: Option<&str>| {
            super::pinned_by_configuration(
                &at(key),
                dialled,
                &fp(&own),
                &super::decode_hex(&castle).unwrap(),
            )
        };
        for key in [
            fp(&own),
            fp(&own).to_uppercase(),
            own.clone(),
            own.to_uppercase(),
        ] {
            assert!(!pinned(&key, Some("10.0.0.1:7447")), "{key}");
        }
        // The key of the device that answered pins the link, to the address
        // of its entry and to any other; an entry without a key pins none.
        for key in [fp(&castle), castle.to_uppercase()] {
            assert!(
                pinned(&key, Some("10.0.0.1:7447"))
                    && pinned(&key, Some("10.0.0.2:7447"))
                    && pinned(&key, None),
                "{key}"
            );
        }
        assert!(!pinned("", Some("10.0.0.1:7447")) && !pinned("", None));
    }

    /// A key that is neither a fingerprint nor a public key gives no pin.
    /// The configuration refuses one, and a peer book that was edited by
    /// hand can hold one. Its address is not dialled as one without a key.
    #[tokio::test]
    async fn an_address_whose_key_gives_no_pin_is_not_connected_to() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (rt, local, temp) = root_runtime();
        // Something answers at the address: a dial without a pin reaches it.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let reached = Arc::new(AtomicUsize::new(0));
        let answering = tokio::spawn({
            let reached = reached.clone();
            async move {
                while let Ok(connection) = listener.accept().await {
                    reached.fetch_add(1, Ordering::SeqCst);
                    drop(connection);
                }
            }
        });
        for key in ["zz", "abcd", &"a".repeat(63)] {
            rt.state.lock().unwrap().mesh.peers.clear();
            let shown =
                dialled_row(&rt, &local, &address, key, |row| row.state != "connecting").await;
            assert_eq!(
                reached.load(Ordering::SeqCst),
                0,
                "the address was connected to, with the key {key}: {shown:?}"
            );
            assert_eq!(shown.state, "backoff", "{key}: {shown:?}");
            assert!(
                shown.pinned && shown.retry_at_ms.is_none(),
                "it is not tried again, with the key {key}: {shown:?}"
            );
            assert!(
                shown
                    .reason
                    .contains("neither a device fingerprint nor a public key"),
                "the row says what is wrong with the key {key}: {shown:?}"
            );
        }
        answering.abort();
        std::fs::remove_dir_all(temp).unwrap();
    }

    /// The row of such an address says what is wrong for as long as the
    /// address is on record: while the root takes a change of its registry
    /// without a new start, while the mesh is inactive, where a row that
    /// said `connecting` says `disconnected`, and once it is active again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_row_of_an_address_whose_key_gives_no_pin_outlasts_a_registry_change_and_an_inactive_mesh(
    ) {
        let (mut rt, _, temp) = root_runtime();
        Arc::get_mut(&mut rt).unwrap().cfg.mesh = Some(crate::intercom::config::MeshConfig {
            listen: Some(String::new()),
            ..Default::default()
        });
        let dir = rt.cfg.state_dir.join("mesh");
        let book = super::json!({"version":1,"peers":[{
            "fingerprint":"zz", "name":"someone",
            "addresses":[{"addr":"127.0.0.1:1","source":"handshake","lastSeenMs":1}],
        }]});
        std::fs::write(dir.join("mesh-peers.json"), book.to_string()).unwrap();
        let shown = || -> Vec<(String, String, Option<u64>)> {
            let state = rt.state.lock().unwrap();
            state
                .mesh
                .peers
                .iter()
                .map(|row| (row.state.clone(), row.reason.clone(), row.retry_at_ms))
                .collect()
        };
        let refused = [(
            "backoff".to_string(),
            super::KEY_GIVES_NO_PIN.to_string(),
            None,
        )];
        let mesh_is =
            |wanted: &'static str| (rt.state.lock().unwrap().mesh.state == wanted).then_some(());
        let mesh = tokio::spawn(super::supervise(rt.clone()));
        wait_for(|| (shown() == refused).then_some(())).await;

        let before = rt.state.lock().unwrap().mesh.stamp.clone();
        super::super::commands::invite(&rt.cfg, Some("1h"), false, rt.clock.now_ms()).unwrap();
        wait_for(|| (rt.state.lock().unwrap().mesh.stamp != before).then_some(())).await;
        assert_eq!(shown(), refused, "after a change of the registry");

        let aside = temp.join("aside");
        std::fs::rename(&dir, &aside).unwrap();
        wait_for(|| mesh_is("inactive")).await;
        assert_eq!(shown(), refused, "while the mesh is inactive");
        std::fs::rename(&aside, &dir).unwrap();
        wait_for(|| mesh_is("active")).await;
        wait_for(|| (shown() == refused).then_some(())).await;

        rt.stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), mesh)
            .await
            .expect("the mesh loop did not stop")
            .unwrap();
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn an_address_that_lost_its_row_is_listed_again_when_it_is_dialled() {
        let (rt, local, temp) = root_runtime();
        let castle = "c".repeat(64);
        // castle was linked through its first address, so the row of its
        // second one was folded away; now the link is gone.
        rt.state.lock().unwrap().mesh.peers = vec![super::PeerLive {
            name: "castle".into(),
            ..row("127.0.0.1:1", &castle, "disconnected")
        }];
        let shown = dialled_row(&rt, &local, "127.0.0.1:2", &castle, |row| {
            row.state == "backoff"
        })
        .await;
        assert_eq!(
            (shown.name.as_str(), shown.fingerprint.as_str()),
            ("castle", castle.as_str()),
            "{shown:?}"
        );
        assert!(
            shown.reason.contains("refused") && shown.pinned && !shown.configured,
            "{shown:?}"
        );
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn an_address_of_a_device_linked_elsewhere_is_on_standby_not_connecting() {
        let (rt, local, temp) = root_runtime();
        let minis = "f".repeat(64);
        up(&rt);
        {
            let mut state = rt.state.lock().unwrap();
            state.links.insert(TEST_LINK).mesh_fingerprint = minis.clone();
            state.mesh.peers = vec![
                row("100.108.191.102:7447", &minis, "connected-inbound"),
                super::PeerLive {
                    reason: "connect timed out".into(),
                    retry_at_ms: Some(1),
                    ..row("192.168.50.197:7447", &minis, "backoff")
                },
            ];
        }
        let shown = dialled_row(&rt, &local, "192.168.50.197:7447", &minis, |row| {
            row.state != "backoff"
        })
        .await;
        assert_eq!(
            shown.state, "standby",
            "minis is linked through another address: this one is not dialled"
        );
        assert!(
            shown.reason.is_empty() && shown.retry_at_ms.is_none(),
            "{shown:?}"
        );
        // The row that carries the link is left as it is.
        let peer = crate::intercom::config::MeshPeer {
            address: "100.108.191.102:7447".into(),
            key: minis,
        };
        let dialer = tokio::spawn(super::dialer_loop(
            rt.clone(),
            local.clone(),
            peer,
            new_work(&rt),
        ));
        tokio::time::sleep(Duration::from_millis(50)).await;
        dialer.abort();
        assert_eq!(
            rows(&rt.state.lock().unwrap().mesh)[0],
            "- connected-inbound 100.108.191.102:7447"
        );
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn the_ip_of_a_link_comes_from_the_record_of_its_device() {
        use super::super::peers::{record_connected, upsert_peer_addr};
        let (rt, _local, temp) = root_runtime();
        let (minis, cube) = ("f".repeat(64), "e".repeat(64));
        // A beacon was heard from the address minis has now; cube had that
        // address before. The beacon's record and cube's come first.
        upsert_peer_addr(&temp, "", "", "192.168.50.20:7447", "lan", 1).unwrap();
        for (fp, name, own, ip) in [
            (&cube, "cube", "10.0.0.2:7447", "10.0.0.2"),
            (&minis, "minis", "192.168.50.197:7447", "192.168.50.197"),
        ] {
            upsert_peer_addr(&temp, fp, name, own, "gossip", 1).unwrap();
            record_connected(
                &temp,
                fp,
                name,
                Some(ip),
                &["192.168.50.20:7447".into()],
                "handshake",
                2,
            )
            .unwrap();
        }
        rt.state.lock().unwrap().mesh.peers = vec![
            super::PeerLive {
                name: "minis".into(),
                ..row("192.168.50.20:7447", &minis, "connected-inbound")
            },
            super::PeerLive {
                name: "cube".into(),
                ..row("10.0.0.2:7447", &cube, "connected-outbound")
            },
        ];
        let net = rt.network_status().await;
        let shown: Vec<(&str, &str)> = net
            .peers
            .iter()
            .map(|p| (p.name.as_str(), p.remote_ip.as_str()))
            .collect();
        assert_eq!(
            shown,
            [("minis", "192.168.50.197"), ("cube", "10.0.0.2")],
            "each link has the IP of its own device"
        );
        assert!(
            net.peers[0]
                .all_addrs
                .iter()
                .any(|a| a.addr == "192.168.50.197:7447"),
            "and that device's addresses: {:?}",
            net.peers[0]
        );
        let devices = crate::intercom::mesh::devices::devices(&net.peers);
        assert_eq!(
            devices[0].address_cell(),
            "192.168.50.197:7447",
            "`mesh status` shows where the inbound link comes from"
        );
        std::fs::remove_dir_all(temp).unwrap();
    }

    fn runtime() -> Shared {
        use std::collections::{HashMap, HashSet};
        Arc::new(Runtime {
            persistence: Default::default(),
            cfg: Config::default(),
            clock: crate::clock::Clock::default(),
            machine: "deadlock-fixture".into(),
            stop: tokio::sync::watch::channel(false).0,
            closing: tokio::sync::watch::channel(false).0,
            rpc_tasks: Mutex::new(Vec::new()),
            native: crate::intercom::native::Native::new(),
            tool_status: tokio::sync::OnceCell::new(),
            mcp_url: Mutex::new(String::new()),
            state: Mutex::new(State {
                sessions: HashMap::new(),
                unpublished: HashMap::new(),
                exited: HashSet::new(),
                messages: HashMap::new(),
                history: HashSet::new(),
                pending_local: HashSet::new(),
                pending_remote: HashSet::new(),
                relay_workspaces: HashSet::new(),
                created: Vec::new(),
                supervised: false,
                incoming: Default::default(),
                subscriptions: HashMap::new(),
                idle_stable: HashMap::new(),
                next_epoch: 0,
                next_conn: 0,
                links: Default::default(),
                aliases: HashMap::new(),
                mcp_status: String::new(),
                native_status: String::new(),
                mesh: Default::default(),
            }),
        })
    }

    fn root_runtime() -> (Shared, Arc<super::LocalIdentity>, std::path::PathBuf) {
        let temp = std::env::temp_dir().join(format!("famulus-transport-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp).unwrap();
        let mut rt = runtime();
        Arc::get_mut(&mut rt).unwrap().cfg.state_dir = temp.clone();
        super::super::commands::create(&rt.cfg, Some("root"), rt.clock.now_ms()).unwrap();
        let local = super::load_snapshot(&rt.cfg).local.unwrap();
        (rt, local, temp)
    }

    #[tokio::test]
    async fn a_new_root_replaces_the_statement_of_one_whose_clock_is_ahead() {
        let (rt, local, temp) = root_runtime();
        let own_fp = super::fingerprint(local.device_spki());
        let root = super::RootAuthority::load(&temp.join("mesh")).unwrap();
        {
            let mut state = rt.state.lock().unwrap();
            state.mesh.live_identity = Some(Arc::new(std::sync::RwLock::new(local.clone())));
            state.mesh.is_root = true;
        }
        let known = || {
            let state = rt.state.lock().unwrap();
            state.mesh.known_root(local.root_spki(), &own_fp, rt.clock.now_ms())
        };
        let ahead = rt.clock.now_ms() + 120_000;
        let former = root.sign_root_device(b"former root", ahead, 86_400_000).unwrap();
        super::keep_root_device(&rt, former.clone());
        assert_eq!(known().unwrap().device_fp, super::fingerprint(b"former root"));

        super::state_root_device(&rt).await;
        let stated = known().unwrap();
        assert_eq!((&stated.device_fp, stated.issued_at), (&own_fp, ahead + 1));
        // It stands until it is due for renewal, and no older one replaces it.
        super::keep_root_device(&rt, former);
        super::state_root_device(&rt).await;
        assert_eq!(known(), Some(stated));

        // Once the root has moved on, to a version that states nothing, the
        // statement that names this machine is known to be wrong here.
        rt.state.lock().unwrap().mesh.is_root = false;
        assert_eq!(known(), None);
        std::fs::remove_dir_all(temp).unwrap();
    }

    /// A link can end while the addresses its peer reported are being written
    /// to the peer book, and the task that handles the frame ends with it.
    /// The write is finished all the same, so the addresses have to be dialled.
    #[tokio::test]
    async fn addresses_recorded_while_their_link_ends_are_still_dialled() {
        let (rt, local, temp) = root_runtime();
        let work = new_work(&rt);
        let castle = "c".repeat(64);
        let frame = super::json!({"type": "mesh_endpoints", "v": 1, "listen_port": 0, "addrs": ["127.0.0.1:1"], "known": []});
        // The mesh loop waits to be told that the peer book has changed.
        let wake = rt.state.lock().unwrap().mesh.peers_wake.clone();
        let told = wake.notified();
        tokio::pin!(told);
        told.as_mut().enable();
        // Every writer of the peer book takes this lock first. Held here, it
        // keeps the frame's addresses from being written until the link has
        // ended, however the threads of this test are scheduled.
        let book_lock = super::identity::sibling_lock_path(&temp.join("mesh"), "peers").unwrap();
        let book_lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(book_lock)
            .unwrap();
        book_lock.lock().unwrap();
        {
            let from = Some(std::net::IpAddr::from(std::net::Ipv4Addr::LOCALHOST));
            let handling = super::handle_mesh_endpoints(&rt, &castle, "castle", from, frame);
            tokio::pin!(handling);
            assert!(
                futures_util::poll!(handling.as_mut()).is_pending(),
                "the frame is handled up to the write"
            );
            // The link ends here: nothing waits for the write any more.
        }
        book_lock.unlock().unwrap();
        let recorded = || {
            super::super::peers::load_peers(&temp)
                .peers
                .iter()
                .any(|peer| peer.fingerprint == castle)
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !recorded() {
            assert!(
                std::time::Instant::now() < deadline,
                "the address was never written to the peer book"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            tokio::time::timeout(Duration::from_secs(10), told)
                .await
                .is_ok(),
            "the address is in the peer book, and the mesh loop was never told"
        );
        // Told, the loop starts a dialer for every address in the book.
        let mut dialers = std::collections::HashMap::new();
        super::sync_dynamic_dialers(&rt, &local, &[], "", &work, &mut dialers);
        assert!(dialers.contains_key("127.0.0.1:1"), "{:?}", dialers.keys());
        for (_, task) in dialers {
            task.abort();
        }
        std::fs::remove_dir_all(temp).unwrap();
    }

    /// Word of a change in the peer book reaches the mesh loop while it is
    /// busy with something else, here its check of the identity files. The
    /// loop has to start the dialers for the new addresses when it is done
    /// with that: nothing tells it a second time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_peer_book_change_is_not_missed_while_the_mesh_loop_is_busy() {
        let (mut rt, local, temp) = root_runtime();
        let clock = crate::clock::Clock::manual_for_test();
        clock.resume_at(1_000_000);
        Arc::get_mut(&mut rt).unwrap().clock = clock.clone();
        Arc::get_mut(&mut rt).unwrap().cfg.mesh = Some(crate::intercom::config::MeshConfig {
            listen: Some("127.0.0.1:0".into()),
            ..Default::default()
        });
        rt.state.lock().unwrap().mesh.stamp = super::mesh_dir_stamp(local.identity_dir());
        let work = new_work(&rt);
        let runner = tokio::spawn({
            let (rt, local, work) = (rt.clone(), local.clone(), work.clone());
            async move { super::run(rt, local, &work).await }
        });
        let manual = clock.manual().unwrap();
        let waiting = || {
            manual
                .status()
                .pending
                .iter()
                .any(|timer| timer.label == "intercom-mesh-stamp")
        };
        let dialled = |address: &str| {
            rt.state
                .lock()
                .unwrap()
                .mesh
                .peers
                .iter()
                .any(|peer| peer.address == address)
        };
        let gate = rt.state.lock().unwrap().mesh.identity_gate.clone();
        let castle = "c".repeat(64);
        // Once told by a link that reports an address, once by a request to reconnect.
        for address in ["127.0.0.1:1", "127.0.0.1:2"] {
            wait_for(|| waiting().then_some(())).await;
            // The loop checks the identity files under this lock. Another
            // thread takes it, and the loop is let out of its wait: it stands
            // at the lock, with its own handle on it, and waits for nothing.
            let handles = Arc::strong_count(&gate);
            let (let_go, held) = std::sync::mpsc::channel::<()>();
            let (locked, is_locked) = std::sync::mpsc::channel::<()>();
            let holder = std::thread::spawn({
                let gate = gate.clone();
                move || {
                    let _gate = gate.lock().unwrap();
                    locked.send(()).unwrap();
                    let _ = held.recv();
                }
            });
            wait_for(|| is_locked.try_recv().ok()).await;
            manual.advance(250);
            wait_for(|| (Arc::strong_count(&gate) == handles + 2).then_some(())).await;

            if address.ends_with(":1") {
                let from = Some(std::net::IpAddr::from(std::net::Ipv4Addr::LOCALHOST));
                let frame = super::json!({"type": "mesh_endpoints", "v": 1, "listen_port": 0, "addrs": [address], "known": []});
                super::handle_mesh_endpoints(&rt, &castle, "castle", from, frame).await;
            } else {
                super::super::peers::upsert_peer_addr(
                    &temp, &castle, "castle", address, "gossip", 2,
                )
                .unwrap();
                rt.mesh_reconnect_now();
            }
            assert!(
                !dialled(address),
                "the loop is busy: it cannot have started a dialer yet"
            );

            let_go.send(()).unwrap();
            holder.join().unwrap();
            let started = tokio::time::timeout(Duration::from_secs(5), async {
                while !dialled(address) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            });
            assert!(
                started.await.is_ok(),
                "{address} is in the peer book, and the mesh loop never started a dialer for it"
            );
        }
        rt.stop.send(true).unwrap();
        runner.await.unwrap();
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn unchanged_endpoint_manifest_is_cached_without_burning_sequence() {
        let (mut rt, local, temp) = root_runtime();
        Arc::get_mut(&mut rt)
            .unwrap()
            .cfg
            .endpoints
            .push(crate::intercom::config::Endpoint {
                name: "hook".into(),
                url: "http://127.0.0.1:1".into(),
                secret: "secret".into(),
                auth: "hmac".into(),
                relay_plaintext: false,
            });
        let now = rt.clock.now_ms();
        let first = local.endpoint_manifest(&rt, now).unwrap().unwrap();
        let sequence_path = local.identity_dir().join("relay-manifest.sequence");
        let first_sequence = std::fs::read(&sequence_path).unwrap();
        let second = local.endpoint_manifest(&rt, now + 1).unwrap().unwrap();
        assert_eq!(second, first);
        assert_eq!(std::fs::read(sequence_path).unwrap(), first_sequence);
        drop(local);
        drop(rt);
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn endpoint_manifest_cache_refreshes_before_skew_window_closes() {
        let (mut rt, local, temp) = root_runtime();
        Arc::get_mut(&mut rt)
            .unwrap()
            .cfg
            .endpoints
            .push(crate::intercom::config::Endpoint {
                name: "hook".into(),
                url: "http://127.0.0.1:1".into(),
                secret: "secret".into(),
                auth: "hmac".into(),
                relay_plaintext: false,
            });
        let now = rt.clock.now_ms();
        let first = local.endpoint_manifest(&rt, now).unwrap().unwrap();
        let refreshed = local
            .endpoint_manifest(
                &rt,
                now + crate::relay::manifest::ENDPOINT_MANIFEST_REFRESH_MARGIN_MS,
            )
            .unwrap()
            .unwrap();
        assert_ne!(refreshed, first);
        assert!(crate::relay::manifest::verify(
            local.root_spki(),
            crate::relay::manifest::strict_base64(&refreshed.1).unwrap(),
            crate::relay::manifest::strict_base64(&refreshed.0).unwrap(),
            now + 2 * crate::relay::manifest::ENDPOINT_MANIFEST_REFRESH_MARGIN_MS,
        )
        .is_ok());
        drop(local);
        drop(rt);
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn endpoint_manifest_cache_does_not_burn_sequence_in_final_credential_margin() {
        let (mut rt, local, temp) = root_runtime();
        Arc::get_mut(&mut rt)
            .unwrap()
            .cfg
            .endpoints
            .push(crate::intercom::config::Endpoint {
                name: "hook".into(),
                url: "http://127.0.0.1:1".into(),
                secret: "secret".into(),
                auth: "hmac".into(),
                relay_plaintext: false,
            });
        let super::identity::MeshIdentity::Ready(mesh) =
            super::identity::load_mesh(local.identity_dir())
        else {
            panic!("root identity not loaded")
        };
        let member = crate::relay::manifest::member(
            local.root_spki(),
            mesh.presentation.as_bytes().to_vec(),
            rt.clock.now_ms(),
        )
        .unwrap();
        let final_margin = member
            .evidence
            .not_after_ms
            .saturating_sub(crate::relay::manifest::ENDPOINT_MANIFEST_REFRESH_MARGIN_MS);
        let first = local.endpoint_manifest(&rt, final_margin).unwrap().unwrap();
        let sequence_path = local.identity_dir().join("relay-manifest.sequence");
        let first_sequence = std::fs::read(&sequence_path).unwrap();
        let second = local
            .endpoint_manifest(&rt, final_margin + 1)
            .unwrap()
            .unwrap();
        assert_eq!(second, first);
        assert_eq!(
            std::fs::read(sequence_path).unwrap(),
            first_sequence,
            "final credential margin burned a manifest sequence",
        );
        drop(local);
        drop(rt);
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn endpoint_manifest_persistence_does_not_block_async_snapshot_worker() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (mut rt, local, temp) = root_runtime();
        Arc::get_mut(&mut rt)
            .unwrap()
            .cfg
            .endpoints
            .push(crate::intercom::config::Endpoint {
                name: "hook".into(),
                url: "http://127.0.0.1:1".into(),
                secret: "secret".into(),
                auth: "hmac".into(),
                relay_plaintext: false,
            });
        up(&rt);
        rt.state.lock().unwrap().mesh.live_identity =
            Some(Arc::new(std::sync::RwLock::new(local.clone())));
        let lock_path =
            super::identity::sibling_lock_path(local.identity_dir(), "relay-manifest").unwrap();
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(lock_path)
            .unwrap();
        lock.lock().unwrap();
        let progressed = Arc::new(AtomicBool::new(false));
        let observed = Arc::new(AtomicBool::new(false));
        let (signal, ready) = tokio::sync::oneshot::channel();
        let progress_task = {
            let progressed = progressed.clone();
            tokio::spawn(async move {
                let _ = ready.await;
                progressed.store(true, Ordering::SeqCst);
            })
        };
        let releaser = {
            let progressed = progressed.clone();
            let observed = observed.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                let _ = signal.send(());
                std::thread::sleep(Duration::from_millis(60));
                observed.store(progressed.load(Ordering::SeqCst), Ordering::SeqCst);
                drop(lock);
            })
        };
        let (out, _rx) = tokio::sync::mpsc::channel(2);
        let wake = tokio::sync::Notify::new();
        let writer = super::SocketWriter {
            traffic: &Default::default(),
            rt: &rt,
            peer_id: TEST_PEER,
            generation: 1,
            out: &out,
            wake: &wake,
            wire2: false,
        };
        assert!(
            super::publish_snapshot(&rt, &writer, &mut String::new(), &mut 0, &mut false).await
        );
        progress_task.await.unwrap();
        releaser.join().unwrap();
        assert!(
            observed.load(Ordering::SeqCst),
            "blocking manifest I/O stalled Tokio"
        );
        drop(out);
        drop(_rx);
        drop(local);
        drop(rt);
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn slow_send_ack_timeout_tears_down_its_link() {
        use super::{drive_session, json, CredentialKind, Direction, MeshWork, Message};
        use tokio::sync::mpsc;
        let (rt, local, temp) = root_runtime();
        let peer_id = [3; 32];
        let id = LinkId::Mesh(peer_id);
        {
            let mut state = rt.state.lock().unwrap();
            state.mesh.force_up(peer_id, id);
            let connection = &mut state.links.insert(id).connection;
            connection.generation = 1;
            connection.peer_not_after = u64::MAX;
        }
        let admitted = super::super::handshake::Admitted {
            traffic: Default::default(),
            peer_spki: vec![],
            peer_name: "peer".into(),
            kind: CredentialKind::First,
            credential_not_after: u64::MAX,
            direction: Direction::Inbound,
            renewal_only: false,
            presented: vec![],
            wire2: false,
            tls_kx: String::new(),
        };
        let work = MeshWork::new(&rt);
        // The initial snapshot fills the writer channel. Keep it full while a
        // slow send produces an RPC reply, and leave the incoming socket open.
        let (out, mut blocked_writer) = mpsc::channel(1);
        let send = Message::Text(
            json!({"type":"send", "id":"send-ack", "message_id":"mid", "to":"pi/missing"})
                .to_string()
                .into(),
        );
        use futures_util::StreamExt;
        let incoming =
            futures_util::stream::iter([Ok(send)]).chain(futures_util::stream::pending());
        let driver = async {
            tokio::time::timeout(
                super::WRITE_TIMEOUT + Duration::from_secs(1),
                drive_session(
                    rt.clone(),
                    id,
                    peer_id,
                    "peer".into(),
                    1,
                    local,
                    admitted,
                    false,
                    None,
                    None,
                    None,
                    &work,
                    &out,
                    super::pushes(),
                    incoming,
                ),
            )
            .await
        };
        let observe = async {
            // Keep the queue full until the slow ACK has timed out, then
            // give the session writer a chance to flush its Close frame.
            tokio::time::sleep(super::WRITE_TIMEOUT + Duration::from_millis(20)).await;
            let snapshot = blocked_writer.try_recv().unwrap();
            assert!(snapshot.to_text().unwrap().contains("snapshot"));
            tokio::time::timeout(Duration::from_millis(500), blocked_writer.recv())
                .await
                .ok()
                .flatten()
        };
        let (ended, close) = tokio::join!(driver, observe);
        assert!(
            matches!(&close, Some(Message::Close(Some(frame))) if u16::from(frame.code) == 1011),
            "write timeout must close with 1011 (internal error), got {close:?}"
        );
        std::fs::remove_dir_all(temp).unwrap();
        assert!(ended.is_ok(), "the failed slow ACK left the link up");
        assert!(!rt.state.lock().unwrap().mesh.peer_up(&peer_id));
    }

    fn add_session(rt: &Shared, sid: &str) -> tokio::sync::mpsc::Receiver<crate::intercom::Push> {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        rt.state.lock().unwrap().sessions.insert(
            sid.into(),
            crate::intercom::Session {
                value: super::json!({"id":sid,"harness":"pi"}),
                owner: 1,
                epoch: 1,
                tx,
                disconnect: None,
                caps: Default::default(),
                idle_since: None,
            },
        );
        rx
    }

    const TEST_PEER: [u8; 32] = [7; 32];
    const TEST_LINK: LinkId = LinkId::Mesh(TEST_PEER);

    fn up(rt: &Shared) {
        let mut state = rt.state.lock().unwrap();
        state.mesh.force_up(TEST_PEER, TEST_LINK);
        let link = state.links.insert(TEST_LINK);
        link.connection.generation = 1;
        link.connection.peer_not_after = u64::MAX;
        link.mesh_raw_name = "trusted".into();
        link.mesh_label = "trusted".into();
    }

    fn new_work(rt: &Shared) -> Arc<super::MeshWork> {
        Arc::new(super::MeshWork::new(rt))
    }

    fn drive_test_socket(
        rt: &Shared,
        local: Arc<super::LocalIdentity>,
        work: Arc<super::MeshWork>,
        incoming: impl futures_util::Stream<
                Item = Result<super::Message, tokio_tungstenite::tungstenite::Error>,
            > + Unpin
            + Send
            + 'static,
    ) -> (
        tokio::task::JoinHandle<()>,
        tokio::sync::mpsc::Receiver<super::Message>,
    ) {
        drive_test_generation(rt, local, work, 1, incoming)
    }

    /// Run a session on the test link as its connection `generation`.
    fn drive_test_generation(
        rt: &Shared,
        local: Arc<super::LocalIdentity>,
        work: Arc<super::MeshWork>,
        generation: u64,
        incoming: impl futures_util::Stream<
                Item = Result<super::Message, tokio_tungstenite::tungstenite::Error>,
            > + Unpin
            + Send
            + 'static,
    ) -> (
        tokio::task::JoinHandle<()>,
        tokio::sync::mpsc::Receiver<super::Message>,
    ) {
        drive_test_pushes(rt, local, work, generation, super::pushes(), incoming)
    }

    /// The same, with the channel the link was given when it was shown.
    fn drive_test_pushes(
        rt: &Shared,
        local: Arc<super::LocalIdentity>,
        work: Arc<super::MeshWork>,
        generation: u64,
        pushes: super::Pushes,
        incoming: impl futures_util::Stream<
                Item = Result<super::Message, tokio_tungstenite::tungstenite::Error>,
            > + Unpin
            + Send
            + 'static,
    ) -> (
        tokio::task::JoinHandle<()>,
        tokio::sync::mpsc::Receiver<super::Message>,
    ) {
        drive_test_device(rt, local, work, TEST_PEER, generation, 64, pushes, incoming)
    }

    /// Run a session on the link of the device `peer` as its connection
    /// `generation`. Its socket takes `room` frames ahead of the test that
    /// reads them.
    #[allow(clippy::too_many_arguments)] // What `drive_session` is given, as a test sets it.
    fn drive_test_device(
        rt: &Shared,
        local: Arc<super::LocalIdentity>,
        work: Arc<super::MeshWork>,
        peer: [u8; 32],
        generation: u64,
        room: usize,
        pushes: super::Pushes,
        incoming: impl futures_util::Stream<
                Item = Result<super::Message, tokio_tungstenite::tungstenite::Error>,
            > + Unpin
            + Send
            + 'static,
    ) -> (
        tokio::task::JoinHandle<()>,
        tokio::sync::mpsc::Receiver<super::Message>,
    ) {
        drive_test_traffic(rt, local, work, peer, generation, room, pushes, Default::default(), false, incoming)
    }

    #[allow(clippy::too_many_arguments)] // What `drive_session` is given, as a test sets it.
    fn drive_test_traffic(
        rt: &Shared,
        local: Arc<super::LocalIdentity>,
        work: Arc<super::MeshWork>,
        peer: [u8; 32],
        generation: u64,
        room: usize,
        pushes: super::Pushes,
        traffic: Arc<super::Traffic>,
        wire2: bool,
        incoming: impl futures_util::Stream<
                Item = Result<super::Message, tokio_tungstenite::tungstenite::Error>,
            > + Unpin
            + Send
            + 'static,
    ) -> (
        tokio::task::JoinHandle<()>,
        tokio::sync::mpsc::Receiver<super::Message>,
    ) {
        let (out, outgoing) = tokio::sync::mpsc::channel(room);
        let rt = rt.clone();
        let task = tokio::spawn(async move {
            let admitted = super::super::handshake::Admitted {
                traffic,
                peer_spki: vec![],
                peer_name: "trusted".into(),
                kind: super::CredentialKind::First,
                credential_not_after: u64::MAX,
                direction: super::Direction::Inbound,
                renewal_only: false,
                presented: vec![],
                wire2,
                tls_kx: String::new(),
            };
            super::drive_session(
                rt,
                LinkId::Mesh(peer),
                peer,
                "trusted".into(),
                generation,
                local,
                admitted,
                false,
                None,
                None,
                None,
                &work,
                &out,
                pushes,
                incoming,
            )
            .await;
        });
        (task, outgoing)
    }

    fn text(value: super::Value) -> super::Message {
        super::Message::Text(value.to_string().into())
    }

    async fn socket_text_until(
        outgoing: &mut tokio::sync::mpsc::Receiver<super::Message>,
        predicate: impl Fn(&super::Value) -> bool,
    ) -> super::Value {
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let frame = outgoing
                    .recv()
                    .await
                    .expect("socket closed before expected frame");
                if let super::Message::Text(payload) = frame {
                    let frame: super::Value = serde_json::from_str(&payload).unwrap();
                    if predicate(&frame) {
                        break frame;
                    }
                }
            }
        })
        .await
        .expect("socket never wrote expected frame")
    }

    fn fill_inbox_then_send(
        rt: Shared,
        frame: super::Value,
    ) -> impl futures_util::Stream<
        Item = Result<super::Message, tokio_tungstenite::tungstenite::Error>,
    > + Unpin {
        let mut frame = Some(frame);
        futures_util::stream::poll_fn(move |_| {
            let Some(frame) = frame.take() else {
                return std::task::Poll::Pending;
            };
            // Fill the link's real inbox from the first poll of the incoming
            // stream: the driver cannot have drained any of these yet.
            let writer = rt
                .state
                .lock()
                .unwrap()
                .links
                .get(TEST_LINK)
                .connection
                .writer
                .clone()
                .unwrap();
            let capacity = writer.max_capacity();
            assert_eq!(capacity, 128);
            for n in 0..capacity {
                assert!(writer
                    .try_send(super::json!({"type":"error","test_sequence":n}).into())
                    .is_ok());
            }
            assert_eq!(writer.capacity(), 0);
            std::task::Poll::Ready(Some(Ok(text(frame))))
        })
    }

    /// The same session over a link that negotiated the v2 wire protocol.
    fn drive_test_wire2(
        rt: &Shared,
        local: Arc<super::LocalIdentity>,
        work: Arc<super::MeshWork>,
        generation: u64,
        incoming: impl futures_util::Stream<
                Item = Result<super::Message, tokio_tungstenite::tungstenite::Error>,
            > + Unpin
            + Send
            + 'static,
    ) -> (
        tokio::task::JoinHandle<()>,
        tokio::sync::mpsc::Receiver<super::Message>,
    ) {
        let pushes = super::pushes();
        drive_test_traffic(rt, local, work, TEST_PEER, generation, 64, pushes, Default::default(), true, incoming)
    }

    fn binary(frame: super::Value) -> super::Message {
        let frame = crate::wire::direct::encode(&frame).expect("a frame");
        super::Message::Binary(crate::wire::encode(&frame).expect("fits").into())
    }

    #[tokio::test]
    async fn a_v2_link_closes_on_text_and_on_bytes_that_are_no_frame() {
        use super::json;
        use futures_util::StreamExt;
        for bad in [
            text(json!({"type":"error","code":"c","message":"m"})),
            super::Message::Binary(vec![0xff; 16].into()),
        ] {
            let (rt, local, temp) = root_runtime();
            up(&rt);
            let stream = futures_util::stream::iter([Ok(bad)]).chain(futures_util::stream::pending());
            let (task, mut out) = drive_test_wire2(&rt, local, new_work(&rt), 1, stream);
            let close = tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    match out.recv().await {
                        Some(super::Message::Close(frame)) => break frame,
                        Some(_) => {}
                        None => panic!("no close"),
                    }
                }
            })
            .await
            .expect("the link stayed up");
            assert_eq!(close.expect("a reason").code, super::CloseCode::Protocol);
            task.await.unwrap();
            std::fs::remove_dir_all(temp).unwrap();
        }
    }

    /// What was taken over JSON is not delivered again when the sender's next
    /// link speaks v2.
    #[tokio::test]
    async fn a_message_sent_again_over_v2_after_json_is_delivered_once() {
        use super::json;
        let (rt, local, temp) = device_runtime();
        let (tx, mut plugin) = tokio::sync::mpsc::channel(8);
        rt.state.lock().unwrap().sessions.insert(
            "pi/target".into(),
            crate::intercom::Session {
                value: json!({"id":"pi/target","harness":"pi"}),
                owner: 1,
                epoch: 1,
                tx,
                disconnect: None,
                caps: Default::default(),
                idle_since: None,
            },
        );
        let now = rt.clock.now_ms();
        let send = json!({"type":"send","id":"one","message_id":"mid","to":"pi/target",
            "from_mode":"prompting","body":"only-once","created_at_ms":now,"expires_at_ms":now + 60_000});
        let work = new_work(&rt);
        let mut delivered = 0;
        for (generation, wire2) in [(1, false), (2, true)] {
            device_up_as(&rt, generation);
            let (frames, incoming) = tokio::sync::mpsc::channel(8);
            let incoming = Box::pin(futures_util::stream::unfold(incoming, |mut rx| async move {
                rx.recv().await.map(|frame| (Ok(frame), rx))
            }));
            let (session, mut outgoing) = if wire2 {
                drive_test_wire2(&rt, local.clone(), work.clone(), generation, incoming)
            } else {
                drive_test_generation(&rt, local.clone(), work.clone(), generation, incoming)
            };
            let message = if wire2 { binary(send.clone()) } else { text(send.clone()) };
            frames.send(message).await.unwrap();
            let ack = socket_text_until(&mut outgoing, |frame| frame["id"] == "one").await;
            assert_eq!(ack["status"], "accepted", "{ack}");
            while let Ok(Some(push)) =
                tokio::time::timeout(Duration::from_millis(300), plugin.recv()).await
            {
                delivered += usize::from(push.value.to_string().contains("only-once"));
                if let Some(written) = push.written {
                    let _ = written.send(Ok(()));
                }
            }
            drop(frames);
            session.await.unwrap();
        }
        assert_eq!(delivered, 1);
        std::fs::remove_dir_all(temp).unwrap();
    }

    /// Clock skew: the member took this for an ordinary link and runs it as
    /// v2, greeting first. The credential reaches it in v2, and its greeting
    /// is not taken for a fault.
    #[tokio::test]
    async fn a_renewal_is_sent_to_a_member_that_speaks_v2() {
        let (rt, local, temp) = root_runtime();
        let peer = first_member(&rt, &temp);
        let spki = peer.device.spki();
        let now = rt.clock.now_ms();
        let credential = super::RootAuthority::load(local.identity_dir())
            .unwrap()
            .admit_first(peer.presentation.as_bytes(), spki, now, 60_000)
            .unwrap();
        let admitted = super::super::handshake::Admitted {
            traffic: Default::default(),
            peer_spki: spki.to_vec(),
            peer_name: "peer".into(),
            kind: super::CredentialKind::Member,
            credential_not_after: u64::MAX,
            direction: super::Direction::Inbound,
            renewal_only: true,
            presented: credential.as_bytes().to_vec(),
            wire2: true,
            tls_kx: String::new(),
        };
        let mut socket = RenewalSocket {
            incoming: [super::Message::Binary(crate::wire::settings().into())].into(),
            ..Default::default()
        };
        assert_eq!(
            super::send_renewal_credential(&rt, &local, &admitted, &mut socket).await,
            Ok(())
        );
        let mut reader = crate::wire::direct::DirectReader::default();
        let mut read = Vec::new();
        let mut closed = None;
        for message in &socket.sent {
            match message {
                super::Message::Binary(bytes) => read.extend(reader.read(bytes).unwrap()),
                super::Message::Close(Some(frame)) => closed = Some(frame.code),
                other => panic!("not a v2 message: {other:?}"),
            }
        }
        assert_eq!(read.len(), 1, "{read:?}");
        assert_eq!(read[0]["type"], "credential");
        assert_eq!(closed, Some(super::CloseCode::Normal));
        std::fs::remove_dir_all(temp).unwrap();
    }

    /// Clock skew: the peer took this device for a member and speaks v2, and
    /// the renewal still arrives.
    #[tokio::test]
    async fn a_renewal_is_taken_from_a_peer_that_speaks_v2() {
        use super::json;
        let (rt, _local, temp) = root_runtime();
        let mut socket = RenewalSocket {
            incoming: [
                super::Message::Binary(crate::wire::settings().into()),
                binary(json!({"type":"snapshot","machine_id":"m","sessions":[]})),
                binary(json!({"type":"credential","v":1,"credential":""})),
                text(json!({"type":"unread"})),
            ]
            .into(),
            sent: Vec::new(),
            stall_close: false,
            pending_read: false,
            close_started: None,
        };
        super::receive_renewal_credential(&rt, &mut socket).await;
        assert_eq!(socket.incoming.len(), 1, "gave up before the credential");
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn two_devices_of_this_version_link_over_v2() {
        let (root_rt, peer_rt, addr, temp, tasks) = supervised_pair(&["ROOT"]).await;
        linked(&root_rt, &peer_rt, &addr).await;
        for rt in [&root_rt, &peer_rt] {
            wait_for(|| {
                let report = rt.state.lock().unwrap().mesh.report();
                let peers = report["peers"].as_array().unwrap().clone();
                peers.iter().any(|peer| peer["wire"] == 2).then_some(())
            })
            .await;
        }
        stop_pair([&root_rt, &peer_rt], tasks, temp).await;
    }

    #[tokio::test]
    async fn slow_send_protocol_failure_tears_down_its_link() {
        use super::json;
        use futures_util::StreamExt;
        let (rt, local, temp) = root_runtime();
        up(&rt);
        let stream = futures_util::stream::iter([Ok(text(json!({"type":"send","id":"bad"})))])
            .chain(futures_util::stream::pending());
        let (task, mut out) = drive_test_socket(&rt, local, new_work(&rt), stream);
        let error = socket_text_until(&mut out, |v| v["id"] == "bad").await;
        assert_eq!(error["code"], "protocol", "{error}");
        let close = tokio::time::timeout(Duration::from_secs(1), out.recv())
            .await
            .expect("protocol error left link up");
        assert!(
            matches!(close, Some(super::Message::Close(Some(frame))) if frame.code == super::CloseCode::Protocol)
        );
        task.await.unwrap();
        std::fs::remove_dir_all(temp).unwrap();
        assert!(!rt.state.lock().unwrap().mesh.peer_up(&TEST_PEER));
    }

    #[tokio::test]
    async fn full_mesh_inbox_does_not_deadlock_idle_followup() {
        use super::json;
        let (rt, local, temp) = root_runtime();
        up(&rt);
        let sub = uuid::Uuid::new_v4().to_string();
        let now = rt.clock.now_ms();
        rt.state.lock().unwrap().subscriptions.insert(
            sub.clone(),
            crate::intercom::Idle {
                watcher: "pi/watcher".into(),
                target: "pi/target".into(),
                mode: "relay".into(),
                status: "subscribed".into(),
                updated_at: now,
                created: now,
                epoch: None,
                backend: "remote".into(),
                remote_origin: "origin".into(),
                remote_machine: "trusted".into(),
                remote_link: Some(TEST_LINK),
                native: false,
                source_identity: String::new(),
                admitting: false,
                superseded: false,
            },
        );
        // Completion of this chained watch emits a follow-up to the same
        // link. The bounded inbox cannot accept it until the reader drains.
        let stream = fill_inbox_then_send(
            rt.clone(),
            json!({"type":"idle_notice","subscription_id":sub,"watcher":"pi/watcher","from":"pi/target","status":"idle"}),
        );
        let (task, mut out) = drive_test_socket(&rt, local, new_work(&rt), stream);
        let followup = socket_text_until(&mut out, |v| v["type"] == "idle_notice").await;
        assert_eq!(followup["subscription_id"], sub);
        assert_eq!(followup["status"], "idle");
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn full_mesh_inbox_and_busy_remote_ops_do_not_lose_receipts() {
        use super::json;
        let (rt, local, temp) = root_runtime();
        up(&rt);
        {
            let mut state = rt.state.lock().unwrap();
            state
                .admit(
                    "mid",
                    "claude/watcher",
                    "pi/target",
                    true,
                    rt.clock.now_ms(),
                )
                .unwrap();
            let delivery = state.messages.get_mut("mid").unwrap();
            delivery.outbound_link = Some(TEST_LINK);
            delivery.reply_link = Some(TEST_LINK);
        }
        let work = new_work(&rt);
        for _ in 0..super::engine::REMOTE_OP_TASKS {
            assert!(super::engine::spawn_remote_op(
                &mut work.ops.lock().unwrap(),
                std::future::pending()
            ));
        }
        let stream = fill_inbox_then_send(
            rt.clone(),
            json!({"type":"receipt","message_id":"mid","from":"pi/target","status":"read"}),
        );
        let (task, mut out) = drive_test_socket(&rt, local, work, stream);
        let receipt = socket_text_until(&mut out, |v| v["type"] == "receipt").await;
        assert_eq!(receipt["message_id"], "mid");
        assert_eq!(receipt["status"], "read");
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn mesh_rpc_replies_bypass_all_64_busy_remote_op_slots() {
        use super::{json, Message};
        use tokio::sync::{mpsc, oneshot};
        let (rt, local, temp) = root_runtime();
        up(&rt);
        let work = new_work(&rt);
        {
            let mut ops = work.ops.lock().unwrap();
            for _ in 0..64 {
                assert!(super::engine::spawn_remote_op(
                    &mut ops,
                    std::future::pending()
                ));
            }
            assert_eq!(ops.len(), 64);
        }
        let (inbound, rx) = mpsc::channel(4);
        let stream = Box::pin(futures_util::stream::unfold(rx, |mut rx| async {
            rx.recv().await.map(|msg| (Ok(msg), rx))
        }));
        let (task, mut out) = drive_test_socket(&rt, local, work.clone(), stream);
        socket_text_until(&mut out, |frame| frame["type"] == "snapshot").await;
        let pending = ["status", "idle_subscribe"].map(|kind| {
            let (tx, rx) = oneshot::channel();
            rt.state
                .lock()
                .unwrap()
                .links
                .get_mut(TEST_LINK)
                .connection
                .pending
                .insert((1, kind.into()), tx);
            rx
        });
        inbound
            .send(text(json!({"type":"status","id":"overflow"})))
            .await
            .unwrap();
        for kind in ["status", "idle_subscribe"] {
            inbound
                .send(text(json!({"type":kind,"id":kind,"rpc_reply":true})))
                .await
                .unwrap();
        }
        for (kind, rx) in ["status", "idle_subscribe"].into_iter().zip(pending) {
            let reply = tokio::time::timeout(Duration::from_secs(1), rx)
                .await
                .expect("saturated work pool blocked an RPC reply")
                .unwrap();
            assert_eq!(reply["id"], kind);
        }
        let capacity = socket_text_until(&mut out, |frame| frame["id"] == "overflow").await;
        assert_eq!(capacity["code"], "unavailable");
        assert_eq!(work.ops.lock().unwrap().len(), 64);
        inbound.send(Message::Close(None)).await.unwrap();
        task.await.unwrap();
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn accepted_plugin_delivery_survives_socket_teardown() {
        use super::{json, Message};
        let (rt, local, temp) = root_runtime();
        up(&rt);
        let work = new_work(&rt);
        let mut plugin = add_session(&rt, "pi/target");
        // Backpressure the plugin before accepting the send. There cannot be
        // an injected frame until we release this placeholder after teardown.
        rt.state.lock().unwrap().sessions["pi/target"]
            .tx
            .try_send(json!({"type":"blocked"}).into())
            .unwrap_or_else(|_| panic!("fill plugin inbox"));
        let (inbound, rx) = tokio::sync::mpsc::channel(2);
        let stream = Box::pin(futures_util::stream::unfold(rx, |mut rx| async {
            rx.recv().await.map(|msg| (Ok(msg), rx))
        }));
        let (task, mut out) = drive_test_socket(&rt, local, work.clone(), stream);
        {
            let mut state = rt.state.lock().unwrap();
            let link = state.links.get_mut(TEST_LINK);
            link.mesh_fingerprint = "authenticated-peer".into();
            link.connection.mesh_root = "authenticated-root".into();
            link.connection.writer = Some(tokio::sync::mpsc::channel(1).0);
        }
        inbound.send(text(json!({"type":"send","id":"rpc","message_id":"mid","to":"pi/target","body":"accepted while blocked",
            "created_at_ms":rt.clock.now_ms(),"expires_at_ms":rt.clock.now_ms()+1000}))).await.unwrap();
        let ack = socket_text_until(&mut out, |v| v["id"] == "rpc").await;
        assert_eq!(ack["status"], "accepted", "{ack}");
        inbound.send(Message::Close(None)).await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        assert!(!rt.state.lock().unwrap().mesh.peer_up(&TEST_PEER));
        assert_eq!(plugin.recv().await.unwrap().value["type"], "blocked");
        let delivery = tokio::time::timeout(Duration::from_secs(1), plugin.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(delivery.value["type"], "deliver");
        assert!(super::str_field(&delivery.value, "message_id").starts_with("remote-"));
        assert_eq!(delivery.value["body"], "accepted while blocked");
        delivery.written.unwrap().send(Ok(())).unwrap();
        let super::MeshWork {
            deliveries, ops, ..
        } = Arc::try_unwrap(work)
            .unwrap_or_else(|_| panic!("socket task retained mesh work after teardown"));
        let mut ops = ops.into_inner().unwrap();
        while let Some(result) = ops.join_next().await {
            result.unwrap();
        }
        drop(ops);
        Arc::try_unwrap(deliveries)
            .unwrap_or_else(|_| panic!("remote op retained delivery lanes after completion"))
            .shutdown()
            .await;
        drop(plugin);
        assert_eq!(
            Arc::strong_count(&rt),
            1,
            "accepted delivery work still retains the runtime at fixture cleanup"
        );
        drop(rt);
        std::fs::remove_dir_all(temp).unwrap();
    }

    /// A Direct message was answered `accepted`: a clean shutdown that never
    /// hands it to its session must still tell the sender, before the links go.
    #[tokio::test]
    async fn a_clean_shutdown_reports_a_queued_direct_message_as_dropped() {
        use super::json;
        let (rt, local, temp) = device_runtime();
        // A link is named by the fingerprint of its device, and a receipt
        // finds its way back by that.
        rt.state.lock().unwrap().links.get_mut(TEST_LINK).mesh_fingerprint = "07".repeat(32);
        let (tx, mut plugin) = tokio::sync::mpsc::channel(8);
        rt.state.lock().unwrap().sessions.insert(
            "pi/target".into(),
            crate::intercom::Session {
                value: json!({"id":"pi/target","harness":"pi"}),
                owner: 1,
                epoch: 1,
                tx,
                disconnect: None,
                caps: Default::default(),
                idle_since: None,
            },
        );
        let (frames, incoming) = tokio::sync::mpsc::channel(8);
        let incoming = Box::pin(futures_util::stream::unfold(incoming, |mut rx| async move {
            rx.recv().await.map(|frame| (Ok(frame), rx))
        }));
        let work = new_work(&rt);
        let (session, mut outgoing) = drive_test_socket(&rt, local, work.clone(), incoming);
        let now = rt.clock.now_ms();
        for mid in ["in-flight", "queued"] {
            frames
                .send(text(json!({"type":"send","id":mid,"message_id":mid,"to":"pi/target","body":"body",
                    "created_at_ms":now,"expires_at_ms":now + 60_000})))
                .await
                .unwrap();
            let ack = socket_text_until(&mut outgoing, |frame| frame["id"] == mid).await;
            assert_eq!(ack["status"], "accepted", "{ack}");
        }
        // The session never confirms the first write, so the second waits.
        let _unconfirmed = tokio::time::timeout(Duration::from_secs(1), plugin.recv())
            .await
            .unwrap()
            .unwrap();

        // The order of `Running::shutdown`.
        rt.drain().await;
        rt.stop.send_replace(true);

        let receipt = socket_text_until(&mut outgoing, |frame| frame["type"] == "receipt").await;
        assert_eq!(receipt["message_id"], "queued", "{receipt}");
        assert_eq!(receipt["status"], "dropped", "{receipt}");
        tokio::time::timeout(Duration::from_secs(5), session).await.unwrap().unwrap();
        std::fs::remove_dir_all(temp).unwrap();
    }

    /// A runtime whose clock only the test moves: no timer of a connection
    /// comes due. The test device is linked, as `device_up_as` shows it.
    fn device_runtime() -> (Shared, Arc<super::LocalIdentity>, std::path::PathBuf) {
        let (mut rt, local, temp) = root_runtime();
        let clock = crate::clock::Clock::manual_for_test();
        clock.resume_at(1_000_000);
        Arc::get_mut(&mut rt).unwrap().clock = clock;
        device_up_as(&rt, 1);
        (rt, local, temp)
    }

    /// The test device's link with its connection `generation` in use, as
    /// that of a device whose messages for local sessions are taken.
    fn device_up_as(rt: &Shared, generation: u64) {
        up_as(rt, generation);
        let mut state = rt.state.lock().unwrap();
        let link = state.links.get_mut(TEST_LINK);
        link.mesh_fingerprint = "authenticated-peer".into();
        link.connection.mesh_root = "authenticated-root".into();
    }

    /// A message of the test device for the local session `to`. `name` is
    /// its id, the id of its request, and its body.
    fn device_send(rt: &Shared, name: &str, to: &str) -> super::Message {
        let now = rt.clock.now_ms();
        text(super::json!({
            "type": "send", "id": name, "message_id": name, "to": to, "body": name,
            "created_at_ms": now, "expires_at_ms": now + 60_000
        }))
    }

    /// The bodies of the next `count` messages a local session is given, in
    /// the order it is given them.
    async fn given(
        session: &mut tokio::sync::mpsc::Receiver<crate::intercom::Push>,
        count: usize,
    ) -> Vec<String> {
        let mut bodies = Vec::new();
        while bodies.len() < count {
            let message = tokio::time::timeout(Duration::from_secs(2), session.recv())
                .await
                .expect("the session was not given a message")
                .unwrap();
            assert_eq!(message.value["type"], "deliver", "{}", message.value);
            bodies.push(message.value["body"].as_str().unwrap().to_string());
            message.written.unwrap().send(Ok(())).unwrap();
        }
        bodies
    }

    /// Wait until the connection has read all it was fed so far: it answers
    /// this ping after that. What it does with a frame as it reads it is
    /// done by then, such as putting a send or a receipt in its lane. Work
    /// it left to a worker or a task of its own may not have run.
    async fn read_so_far(
        feed: &tokio::sync::mpsc::UnboundedSender<super::Message>,
        out: &mut tokio::sync::mpsc::Receiver<super::Message>,
        mark: &str,
    ) {
        feed.send(super::Message::Ping(mark.as_bytes().to_vec().into()))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let frame = out.recv().await.expect("the connection ended");
                if matches!(&frame, super::Message::Pong(payload) if payload.as_ref() == mark.as_bytes())
                {
                    break;
                }
            }
        })
        .await
        .expect("the connection answered no ping");
    }

    // Regression: each send was a task of its own up to the queue of its
    // target, so one that was slower on the way was overtaken by the next.
    #[tokio::test]
    async fn sends_for_one_session_are_queued_in_the_order_their_connection_read_them() {
        let (rt, local, temp) = device_runtime();
        let mut session = add_session(&rt, "pi/target");
        let (feed, incoming) = frame_feed();
        let (task, mut out) = drive_test_socket(&rt, local, new_work(&rt), incoming);
        // The first send stops short of the queue of its target. So would
        // the second, if it got that far.
        let mut first = super::held::hold("send first");
        let mut second = super::held::hold("send second");
        feed.send(device_send(&rt, "first", "pi/target")).unwrap();
        first.reached().await;
        feed.send(device_send(&rt, "second", "pi/target")).unwrap();
        read_so_far(&feed, &mut out, "after second").await;
        // The second is read, and goes no further while the first is on
        // its way.
        assert!(
            !second.reached_once_all_else_has_run().await,
            "a send got as far as the queue of its target ahead of one read before it"
        );
        first.release();
        second.reached().await;
        second.release();
        assert_eq!(given(&mut session, 2).await, ["first", "second"]);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn sends_for_two_sessions_on_one_connection_each_keep_their_order() {
        let (rt, local, temp) = device_runtime();
        let mut one = add_session(&rt, "pi/one");
        let mut two = add_session(&rt, "pi/two");
        let (feed, incoming) = frame_feed();
        let (task, mut out) = drive_test_socket(&rt, local, new_work(&rt), incoming);
        let mut first = super::held::hold("send one-a");
        let mut later = super::held::hold("send one-b");
        feed.send(device_send(&rt, "one-a", "pi/one")).unwrap();
        first.reached().await;
        for (name, to) in [
            ("two-a", "pi/two"),
            ("one-b", "pi/one"),
            ("two-b", "pi/two"),
        ] {
            feed.send(device_send(&rt, name, to)).unwrap();
        }
        read_so_far(&feed, &mut out, "after two-b").await;
        // The session's second send is read, and goes no further while its
        // first is on its way.
        assert!(
            !later.reached_once_all_else_has_run().await,
            "a send got as far as the queue of its target ahead of one read before it"
        );
        first.release();
        later.reached().await;
        later.release();
        assert_eq!(given(&mut one, 2).await, ["one-a", "one-b"]);
        assert_eq!(given(&mut two, 2).await, ["two-a", "two-b"]);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn a_send_that_finds_the_send_lane_full_is_refused_and_the_others_keep_their_order() {
        use super::{json, SENDS_PENDING};
        let (rt, local, temp) = device_runtime();
        let mut session = add_session(&rt, "pi/target");
        let (feed, incoming) = frame_feed();
        let (task, mut out) = drive_test_socket(&rt, local, new_work(&rt), incoming);
        // The worker stops at the first send, and the lane fills behind it.
        // The send with the worker has a place as those in the lane have.
        let mut first = super::held::hold("send first");
        feed.send(device_send(&rt, "first", "pi/target")).unwrap();
        first.reached().await;
        let queued: Vec<String> = (1..SENDS_PENDING).map(|n| format!("queued-{n}")).collect();
        for name in &queued {
            feed.send(device_send(&rt, name, "pi/target")).unwrap();
        }
        feed.send(device_send(&rt, "one-too-many", "pi/target"))
            .unwrap();
        // The connection is still read, and its other requests are served.
        feed.send(text(json!({"type":"status","id":"asked"})))
            .unwrap();
        let refused = socket_text_until(&mut out, |v| v["id"] == "one-too-many").await;
        assert_eq!(
            (refused["type"].as_str(), refused["code"].as_str()),
            (Some("error"), Some("unavailable")),
            "{refused}"
        );
        let status = socket_text_until(&mut out, |v| v["id"] == "asked").await;
        assert_eq!(status["type"], "status", "{status}");
        first.release();
        // The lane has room again once the last send in it is answered.
        let last = queued.last().unwrap().clone();
        let answered = socket_text_until(&mut out, |v| v["id"] == last.as_str()).await;
        assert_eq!(answered["status"], "accepted", "{answered}");
        feed.send(device_send(&rt, "after", "pi/target")).unwrap();
        // What the connection writes meanwhile is read: it stops at a
        // socket that takes no more.
        let bodies = tokio::select! {
            bodies = given(&mut session, SENDS_PENDING + 1) => bodies,
            _ = async { while out.recv().await.is_some() {} } => panic!("the connection ended"),
        };
        let mut expected = vec!["first".to_string()];
        expected.extend(queued);
        expected.push("after".into());
        assert_eq!(bodies, expected);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        std::fs::remove_dir_all(temp).unwrap();
    }

    const OTHER_PEER: [u8; 32] = [8; 32];
    const OTHER_LINK: LinkId = LinkId::Mesh(OTHER_PEER);

    /// A second device, linked as `device_up_as` links the test device.
    fn other_device_up(rt: &Shared) {
        let mut state = rt.state.lock().unwrap();
        state.mesh.force_up(OTHER_PEER, OTHER_LINK);
        let link = state.links.insert(OTHER_LINK);
        link.connection.generation = 1;
        link.connection.peer_not_after = u64::MAX;
        link.mesh_raw_name = "other".into();
        link.mesh_label = "other".into();
        link.mesh_fingerprint = "other-peer".into();
        link.connection.mesh_root = "authenticated-root".into();
    }

    /// The test device and a second one, each on a connection of its own,
    /// with the work of one daemon. The test device has sent all the sends
    /// there is room for: its worker stops at `first`, and the others, whose
    /// names are returned, wait behind it.
    #[allow(clippy::type_complexity)] // Two test sockets, as `drive_test_socket` gives each.
    async fn two_devices_and_no_room_for_a_send(
        rt: &Shared,
        local: Arc<super::LocalIdentity>,
        work: &Arc<super::MeshWork>,
    ) -> (
        super::held::Held,
        Vec<String>,
        [(
            tokio::sync::mpsc::UnboundedSender<super::Message>,
            tokio::task::JoinHandle<()>,
            tokio::sync::mpsc::Receiver<super::Message>,
        ); 2],
    ) {
        other_device_up(rt);
        let (feed, incoming) = frame_feed();
        let (task, mut out) = drive_test_socket(rt, local.clone(), work.clone(), incoming);
        let (other_feed, incoming) = frame_feed();
        let (other, other_out) = drive_test_device(
            rt,
            local,
            work.clone(),
            OTHER_PEER,
            1,
            64,
            super::pushes(),
            incoming,
        );
        let mut first = super::held::hold("send first");
        feed.send(device_send(rt, "first", "pi/target")).unwrap();
        first.reached().await;
        let queued: Vec<String> = (1..super::SENDS_PENDING)
            .map(|n| format!("queued-{n}"))
            .collect();
        for name in &queued {
            feed.send(device_send(rt, name, "pi/target")).unwrap();
        }
        read_so_far(&feed, &mut out, "all read").await;
        (
            first,
            queued,
            [(feed, task, out), (other_feed, other, other_out)],
        )
    }

    /// The answer to a send that found no room.
    fn assert_no_room(refused: &super::Value) {
        assert_eq!(
            (refused["type"].as_str(), refused["code"].as_str()),
            (Some("error"), Some("unavailable")),
            "{refused}"
        );
        assert_eq!(
            refused["message"], "mesh operation capacity reached; retry later",
            "{refused}"
        );
    }

    // Regression: each connection had room of its own for the sends it read,
    // so what waited was bounded per connection and not for the daemon.
    #[tokio::test]
    async fn the_sends_waiting_on_all_connections_share_one_bound() {
        use super::{json, SENDS_PENDING};
        let (rt, local, temp) = device_runtime();
        let mut session = add_session(&rt, "pi/target");
        let work = new_work(&rt);
        let (first, queued, [(_feed, task, mut out), (other_feed, other, mut other_out)]) =
            two_devices_and_no_room_for_a_send(&rt, local, &work).await;
        other_feed
            .send(device_send(&rt, "refused", "pi/target"))
            .unwrap();
        // The connection is still read, and its other requests are served.
        other_feed
            .send(text(json!({"type":"status","id":"asked"})))
            .unwrap();
        let refused = socket_text_until(&mut other_out, |v| v["id"] == "refused").await;
        assert_no_room(&refused);
        let status = socket_text_until(&mut other_out, |v| v["id"] == "asked").await;
        assert_eq!(status["type"], "status", "{status}");
        first.release();
        // There is room again once the sends that had it are answered.
        let last = queued.last().unwrap().clone();
        let answered = socket_text_until(&mut out, |v| v["id"] == last.as_str()).await;
        assert_eq!(answered["status"], "accepted", "{answered}");
        other_feed
            .send(device_send(&rt, "admitted", "pi/target"))
            .unwrap();
        let answered = socket_text_until(&mut other_out, |v| v["id"] == "admitted").await;
        assert_eq!(answered["status"], "accepted", "{answered}");
        // What the first connection writes meanwhile is read: it stops at a
        // socket that takes no more.
        let bodies = tokio::select! {
            bodies = given(&mut session, SENDS_PENDING + 1) => bodies,
            _ = async { while out.recv().await.is_some() {} } => panic!("the connection ended"),
        };
        let mut expected = vec!["first".to_string()];
        expected.extend(queued);
        expected.push("admitted".into());
        assert_eq!(bodies, expected);
        for task in [task, other] {
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
        }
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn the_sends_a_connection_ends_with_leave_their_room_to_the_other_connections() {
        use super::SENDS_PENDING;
        let (rt, local, temp) = device_runtime();
        let mut session = add_session(&rt, "pi/target");
        let work = new_work(&rt);
        let (_first, _queued, [(feed, task, _out), (other_feed, other, mut other_out)]) =
            two_devices_and_no_room_for_a_send(&rt, local, &work).await;
        other_feed
            .send(device_send(&rt, "refused", "pi/target"))
            .unwrap();
        let refused = socket_text_until(&mut other_out, |v| v["id"] == "refused").await;
        assert_no_room(&refused);
        // The first connection ends with none of its sends answered.
        feed.send(super::Message::Close(None)).unwrap();
        task.await.unwrap();
        // Its worker is dropped after it, and the sends it had with it.
        let all = tokio::time::timeout(
            Duration::from_secs(2),
            work.sends.acquire_many(SENDS_PENDING as u32),
        )
        .await
        .expect("a connection that ended kept the room of its sends")
        .unwrap();
        drop(all);
        other_feed
            .send(device_send(&rt, "admitted", "pi/target"))
            .unwrap();
        let answered = socket_text_until(&mut other_out, |v| v["id"] == "admitted").await;
        assert_eq!(answered["status"], "accepted", "{answered}");
        assert_eq!(given(&mut session, 1).await, ["admitted"]);
        other.abort();
        assert!(other.await.unwrap_err().is_cancelled());
        std::fs::remove_dir_all(temp).unwrap();
    }

    /// The device connects again as `generation`, after the connection it
    /// had ended, and sends `after` to `pi/target`. What that session is
    /// given next is returned: `after`, unless a send of the ended
    /// connection was queued for the session and not given to it yet.
    async fn next_given_after_reconnect(
        rt: &Shared,
        local: Arc<super::LocalIdentity>,
        work: Arc<super::MeshWork>,
        generation: u64,
        session: &mut tokio::sync::mpsc::Receiver<crate::intercom::Push>,
    ) -> Vec<String> {
        device_up_as(rt, generation);
        let (feed, incoming) = frame_feed();
        let (next, mut out) = drive_test_generation(rt, local, work, generation, incoming);
        feed.send(device_send(rt, "after", "pi/target")).unwrap();
        let answered = socket_text_until(&mut out, |v| v["id"] == "after").await;
        assert_eq!(answered["status"], "accepted", "{answered}");
        let bodies = given(session, 1).await;
        next.abort();
        assert!(next.await.unwrap_err().is_cancelled());
        bodies
    }

    // Regression: the worker told the connection of the send that failed and
    // took the next from its lane. That one was queued for its target and
    // answered before the connection closed.
    #[tokio::test]
    async fn a_send_read_after_one_that_closes_the_connection_is_not_queued() {
        use super::json;
        let (rt, local, temp) = device_runtime();
        let mut session = add_session(&rt, "pi/target");
        let work = new_work(&rt);
        let (feed, incoming) = frame_feed();
        let (task, mut out) = drive_test_socket(&rt, local.clone(), work.clone(), incoming);
        // The worker stops at a first send. Two wait behind it in the lane
        // before it goes on: one with no message id, then a valid one.
        let mut first = super::held::hold("send first");
        feed.send(device_send(&rt, "first", "pi/target")).unwrap();
        first.reached().await;
        feed.send(text(
            json!({"type":"send","id":"bad","to":"pi/target","body":"bad"}),
        ))
        .unwrap();
        feed.send(device_send(&rt, "good", "pi/target")).unwrap();
        read_so_far(&feed, &mut out, "both read").await;
        first.release();
        // All the connection writes from here on, up to the frame it closes
        // with.
        let mut written = Vec::new();
        let close = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match out.recv().await {
                    Some(super::Message::Text(payload)) => {
                        written.push(serde_json::from_str::<super::Value>(&payload).unwrap())
                    }
                    Some(super::Message::Close(close)) => break close,
                    Some(_) => {}
                    None => panic!("the connection ended with no close frame"),
                }
            }
        })
        .await
        .expect("the send that failed left the connection open");
        assert!(
            matches!(&close, Some(frame) if u16::from(frame.code) == 1002),
            "a protocol error must close with 1002, got {close:?}"
        );
        let failed = written.iter().find(|v| v["id"] == "bad");
        assert_eq!(
            failed.map(|v| v["code"].as_str()),
            Some(Some("protocol")),
            "{written:?}"
        );
        task.await.unwrap();
        assert!(!rt.state.lock().unwrap().mesh.peer_up(&TEST_PEER));
        assert_eq!(given(&mut session, 1).await, ["first"]);
        // The send read after the one that failed got no answer, and was
        // not queued for the session: a later one is what the session is
        // given next.
        let answers: Vec<&super::Value> = written.iter().filter(|v| v["id"] == "good").collect();
        let next = next_given_after_reconnect(&rt, local, work, 2, &mut session).await;
        assert_eq!(
            (answers, next),
            (Vec::new(), vec!["after".to_string()]),
            "a send was taken up after the one that closed its connection"
        );
        std::fs::remove_dir_all(temp).unwrap();
    }

    // The same when the answer to a send is not written in time: the
    // connection closes for that too.
    #[tokio::test(start_paused = true)]
    async fn a_send_read_after_one_whose_answer_was_not_written_is_not_queued() {
        let (rt, local, temp) = device_runtime();
        let mut session = add_session(&rt, "pi/target");
        let work = new_work(&rt);
        let (feed, incoming) = frame_feed();
        // The socket takes the first snapshot, and nothing while that is
        // not read: no answer is written.
        let (task, mut out) = drive_test_device(
            &rt,
            local.clone(),
            work.clone(),
            TEST_PEER,
            1,
            1,
            super::pushes(),
            incoming,
        );
        feed.send(device_send(&rt, "unanswered", "pi/target"))
            .unwrap();
        feed.send(device_send(&rt, "good", "pi/target")).unwrap();
        assert_eq!(given(&mut session, 1).await, ["unanswered"]);
        // The time to write the answer in passes, as time does on a paused
        // clock: once nothing else is left to do, and so with the second
        // send read. Then the socket has room for the frame that closes it.
        tokio::time::sleep(super::WRITE_TIMEOUT + Duration::from_millis(20)).await;
        let snapshot = out.try_recv().unwrap();
        assert!(snapshot.to_text().unwrap().contains("snapshot"));
        let close = tokio::time::timeout(Duration::from_millis(500), out.recv())
            .await
            .ok()
            .flatten();
        assert!(
            matches!(&close, Some(super::Message::Close(Some(frame))) if u16::from(frame.code) == 1011),
            "an answer not written in time must close with 1011, got {close:?}"
        );
        task.await.unwrap();
        tokio::time::resume();
        assert_eq!(
            next_given_after_reconnect(&rt, local, work, 2, &mut session).await,
            ["after"],
            "a send was taken up after the one that closed its connection"
        );
        std::fs::remove_dir_all(temp).unwrap();
    }

    /// Nothing orders the sends of a replaced connection against those of
    /// the one in use: each is queued when it gets to the queue. The send of
    /// the replaced connection waits here before the last look at its
    /// connection, which is still read then, so it is taken.
    #[tokio::test]
    async fn sends_of_a_replaced_connection_and_of_the_one_in_use_are_queued_as_each_gets_to_the_queue(
    ) {
        let (rt, local, temp) = device_runtime();
        let mut session = add_session(&rt, "pi/target");
        let work = new_work(&rt);
        let (old_feed, incoming) = frame_feed();
        let (old, mut old_out) = drive_test_socket(&rt, local.clone(), work.clone(), incoming);
        let mut pending = super::held::hold("send old");
        old_feed.send(device_send(&rt, "old", "pi/target")).unwrap();
        pending.reached().await;
        // What admission does when the device's next connection wins: that
        // one is in use, and the first is read until it closes.
        {
            let mut state = rt.state.lock().unwrap();
            super::supersede(&mut state, TEST_LINK);
            state.links.get_mut(TEST_LINK).connection.generation = 2;
            state.mesh.arbitration.insert(
                TEST_PEER,
                super::Arbitration {
                    generation: 2,
                    direction: super::Direction::Inbound,
                    started_ms: 0,
                    id: TEST_LINK,
                },
            );
        }
        let (feed, incoming) = frame_feed();
        let (new, mut out) = drive_test_generation(&rt, local, work, 2, incoming);
        feed.send(device_send(&rt, "new", "pi/target")).unwrap();
        let answered = socket_text_until(&mut out, |v| v["id"] == "new").await;
        assert_eq!(answered["status"], "accepted", "{answered}");
        assert_eq!(
            given(&mut session, 1).await,
            ["new"],
            "a send of the connection in use waited for one of the replaced connection"
        );
        // The replaced connection is still read, so its send is taken once
        // it gets to the queue: behind the one that got there before it.
        pending.release();
        let answered = socket_text_until(&mut old_out, |v| v["id"] == "old").await;
        assert_eq!(answered["status"], "accepted", "{answered}");
        assert_eq!(given(&mut session, 1).await, ["old"]);
        for task in [old, new] {
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
        }
        std::fs::remove_dir_all(temp).unwrap();
    }

    /// The send waits before the last look at its connection, and its worker
    /// is dropped there when the connection ends: on the one thread of this
    /// test, nothing runs between the two. A connection that ends after that
    /// look and before the push is not what this shows; such a send is
    /// still queued.
    #[tokio::test]
    async fn a_send_whose_connection_ended_before_it_was_last_looked_at_is_not_queued() {
        let (rt, local, temp) = device_runtime();
        let mut session = add_session(&rt, "pi/target");
        let work = new_work(&rt);
        let (old_feed, incoming) = frame_feed();
        let (old, _old_out) = drive_test_socket(&rt, local.clone(), work.clone(), incoming);
        let mut pending = super::held::hold("send old");
        old_feed.send(device_send(&rt, "old", "pi/target")).unwrap();
        pending.reached().await;
        // The connection ends, and the device connects again.
        old_feed.send(super::Message::Close(None)).unwrap();
        old.await.unwrap();
        device_up_as(&rt, 2);
        let (feed, incoming) = frame_feed();
        let (new, mut out) = drive_test_generation(&rt, local, work, 2, incoming);
        feed.send(device_send(&rt, "new", "pi/target")).unwrap();
        let answered = socket_text_until(&mut out, |v| v["id"] == "new").await;
        assert_eq!(answered["status"], "accepted", "{answered}");
        assert_eq!(
            given(&mut session, 1).await,
            ["new"],
            "a send of the next connection waited for one of the connection that ended"
        );
        // The send that the ended connection had not queued is let go. It
        // is the session's next message if it is queued at all.
        pending.release();
        feed.send(device_send(&rt, "newer", "pi/target")).unwrap();
        assert_eq!(given(&mut session, 1).await, ["newer"]);
        new.abort();
        assert!(new.await.unwrap_err().is_cancelled());
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn mesh_receipt_pushes_only_valid_forward_transitions() {
        let rt = runtime();
        let id = LinkId::Mesh([1; 32]);
        let mut plugin = add_session(&rt, "pi/watcher");
        {
            let mut state = rt.state.lock().unwrap();
            state
                .admit("mid", "pi/watcher", "pi/peer", true, rt.clock.now_ms())
                .unwrap();
            state.messages.get_mut("mid").unwrap().outbound_link = Some(id);
        }
        let ((), observed) = tokio::join!(
            async {
                for status in ["delivered", "read", "delivered", "read", "invented"] {
                    super::handle_mesh_receipt(
                        &rt,
                        id,
                        &super::json!({"message_id":"mid","from":"pi/peer","status":status}),
                    )
                    .await;
                }
                // Close the test plugin only after the final receipt is processed.
                rt.state.lock().unwrap().sessions.remove("pi/watcher");
            },
            async {
                let mut observed = Vec::new();
                while let Some(frame) = plugin.recv().await {
                    observed.push(frame.value["status"].as_str().unwrap().to_string());
                    frame.written.unwrap().send(Ok(())).unwrap();
                }
                observed
            }
        );
        assert_eq!(observed, ["delivered", "read"]);
        assert_eq!(rt.state.lock().unwrap().messages["mid"].status, "read");
    }

    #[tokio::test]
    async fn mesh_receipts_advance_without_a_plugin_for_codex_and_anonymous_senders() {
        use super::json;
        for origin in ["codex/thread", ""] {
            let rt = runtime();
            {
                let mut state = rt.state.lock().unwrap();
                state
                    .admit("mid", origin, "pi/peer", true, rt.clock.now_ms())
                    .unwrap();
                let delivery = state.messages.get_mut("mid").unwrap();
                assert_eq!(delivery.status, "accepted");
                delivery.outbound_link = Some(TEST_LINK);
            }
            for status in ["delivered", "read"] {
                super::handle_mesh_receipt(
                    &rt,
                    TEST_LINK,
                    &json!({
                        "message_id":"mid","from":"pi/peer","status":status
                    }),
                )
                .await;
                let state = rt.state.lock().unwrap();
                assert_eq!(state.messages["mid"].status, status, "origin={origin:?}");
            }
        }
    }

    #[tokio::test]
    async fn failed_local_receipt_can_be_replayed() {
        use super::json;
        let rt = runtime();
        let mut plugin = add_session(&rt, "pi/sender");
        {
            let mut state = rt.state.lock().unwrap();
            state
                .admit("mid", "pi/sender", "pi/target", true, rt.clock.now_ms())
                .unwrap();
            state.messages.get_mut("mid").unwrap().outbound_link = Some(TEST_LINK);
        }
        let receipt = json!({"message_id":"mid","from":"pi/target","status":"read"});
        for (result, expected) in [(Err("write failed".into()), "accepted"), (Ok(()), "read")] {
            tokio::join!(
                super::handle_mesh_receipt(&rt, TEST_LINK, &receipt),
                async {
                    let pushed = tokio::time::timeout(Duration::from_secs(1), plugin.recv())
                        .await
                        .unwrap()
                        .unwrap();
                    assert_eq!(pushed.value["status"], "read");
                    pushed.written.unwrap().send(result).unwrap();
                }
            );
            let state = rt.state.lock().unwrap();
            assert_eq!(state.messages["mid"].status, expected);
            // The write that failed is counted, and the one that did not is not.
            assert_eq!(
                state.mesh.report()["receiptsDropped"],
                dropped_receipts(&[("localWriteFailed", 1)])
            );
        }
    }

    /// What the status report says of the receipts this machine read off a
    /// mesh connection and did not pass on: none, but `counted` by cause.
    fn dropped_receipts(counted: &[(&str, u64)]) -> super::Value {
        let mut dropped = super::json!({
            "overflow": 0, "connectionEnded": 0, "nativeTimeout": 0, "localWriteFailed": 0
        });
        for (cause, count) in counted {
            dropped[*cause] = super::json!(count);
        }
        dropped
    }

    /// That part of the status report of `rt`.
    async fn reported_dropped_receipts(rt: &Shared) -> super::Value {
        rt.status_report().await["mesh"]["receiptsDropped"].clone()
    }

    /// A message `origin` sent to `pi/target` on the test device.
    fn sent_to_device(rt: &Shared, origin: &str) {
        let mut state = rt.state.lock().unwrap();
        state
            .admit("mid", origin, "pi/target", true, rt.clock.now_ms())
            .unwrap();
        state.messages.get_mut("mid").unwrap().outbound_link = Some(TEST_LINK);
    }

    /// What the test device tells of that message.
    fn receipt_of_device(status: &str) -> super::Message {
        text(super::json!({
            "type": "receipt", "message_id": "mid", "from": "pi/target", "status": status
        }))
    }

    #[tokio::test]
    async fn receipts_that_find_the_receipt_lane_full_are_counted_in_the_status_report() {
        let (rt, local, temp) = device_runtime();
        sent_to_device(&rt, "codex/sender");
        let (feed, incoming) = frame_feed();
        let (task, mut out) = drive_test_socket(&rt, local, new_work(&rt), incoming);
        // The worker stops with the first receipt in hand, and the lane
        // fills behind it. Three more find it full.
        let mut first = super::held::hold("receipt");
        feed.send(receipt_of_device("delivered")).unwrap();
        first.reached().await;
        for _ in 0..super::RECEIPT_LANE + 3 {
            feed.send(receipt_of_device("delivered")).unwrap();
        }
        // The device is told that all of them were read.
        read_so_far(&feed, &mut out, "after the burst").await;
        assert_eq!(
            reported_dropped_receipts(&rt).await,
            dropped_receipts(&[("overflow", 3)])
        );
        assert!(rt.state.lock().unwrap().mesh.peer_up(&TEST_PEER));
        first.release();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn receipts_that_are_passed_on_are_not_counted_as_dropped() {
        let (rt, local, temp) = device_runtime();
        let mut sender = add_session(&rt, "pi/sender");
        sent_to_device(&rt, "pi/sender");
        let (feed, incoming) = frame_feed();
        let (task, _out) = drive_test_socket(&rt, local, new_work(&rt), incoming);
        for status in ["delivered", "read"] {
            feed.send(receipt_of_device(status)).unwrap();
            let passed_on = tokio::time::timeout(Duration::from_secs(2), sender.recv())
                .await
                .expect("the sender's session was not given the receipt")
                .unwrap();
            assert_eq!(passed_on.value["status"], status);
            passed_on.written.unwrap().send(Ok(())).unwrap();
        }
        // The connection ends with nothing left in its lane.
        feed.send(super::Message::Close(None)).unwrap();
        task.await.unwrap();
        assert_eq!(rt.state.lock().unwrap().messages["mid"].status, "read");
        assert_eq!(reported_dropped_receipts(&rt).await, dropped_receipts(&[]));
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn receipts_left_in_the_lane_of_a_connection_that_ends_are_counted_in_the_status_report()
    {
        let (rt, local, temp) = device_runtime();
        sent_to_device(&rt, "codex/sender");
        let (feed, incoming) = frame_feed();
        let (task, mut out) = drive_test_socket(&rt, local, new_work(&rt), incoming);
        // The worker stops with the first receipt in hand, and four wait
        // in the lane behind it.
        let mut first = super::held::hold("receipt");
        for _ in 0..5 {
            feed.send(receipt_of_device("delivered")).unwrap();
        }
        first.reached().await;
        // The device is told that they were read, and its connection ends.
        read_so_far(&feed, &mut out, "after the receipts").await;
        feed.send(super::Message::Close(None)).unwrap();
        task.await.unwrap();
        // The worker is dropped after its connection, and what it held is
        // counted then.
        first.dropped().await;
        assert_eq!(
            rt.state.lock().unwrap().mesh.report()["receiptsDropped"],
            dropped_receipts(&[("connectionEnded", 5)])
        );
        assert_eq!(
            reported_dropped_receipts(&rt).await,
            dropped_receipts(&[("connectionEnded", 5)])
        );
        assert_eq!(
            rt.state.lock().unwrap().messages["mid"].status,
            "accepted",
            "a receipt of the ended connection was passed on"
        );
        std::fs::remove_dir_all(temp).unwrap();
    }

    // The wait for the sender's session is on tokio's clock: paused, it
    // moves on only when nothing else is left to do.
    #[tokio::test(start_paused = true)]
    async fn a_receipt_that_a_pi_senders_session_does_not_confirm_in_time_is_counted() {
        use super::json;
        let rt = runtime();
        // A Pi session that takes the receipt and never says it wrote it.
        let _stalled = add_session(&rt, "pi/sender");
        {
            let mut state = rt.state.lock().unwrap();
            state
                .admit("to-pi", "pi/sender", "pi/target", true, rt.clock.now_ms())
                .unwrap();
            state.messages.get_mut("to-pi").unwrap().outbound_link = Some(TEST_LINK);
        }
        let receipt = json!({"message_id":"to-pi","from":"pi/target","status":"read"});
        super::handle_mesh_receipt(&rt, TEST_LINK, &receipt).await;
        assert_eq!(
            rt.state.lock().unwrap().mesh.report()["receiptsDropped"],
            dropped_receipts(&[("localWriteFailed", 1)])
        );
    }

    /// What is kept of the message `to-claude` for passing its status on:
    /// the status, whether the session of its sender is still owed it,
    /// whether it is being passed on now, and when it is next due.
    #[cfg(unix)]
    fn owed_to_claude(rt: &Shared) -> (String, bool, bool, u64) {
        let state = rt.state.lock().unwrap();
        let delivery = &state.messages["to-claude"];
        (
            delivery.status.clone(),
            state.active("to-claude"),
            delivery.forwarding,
            delivery.retry_at,
        )
    }

    // A receipt for a Claude sender goes the way it does outside tests. The
    // message is recorded as a send of the session's own to another device
    // is: no link to answer on, and no reply address, which a send through
    // the MCP tool or the CLI does not bring. `delivered` is a status the
    // adapter writes to the session. For that it needs the reply alias of
    // the target, and it waits up to 2 s for the aliases to come up: here
    // they never do, and the wait outlasts the second a receipt is given.
    // The write to the session's socket is not reached. A stall of that
    // write is not staged: the adapter opens a connection for each frame,
    // and a local socket takes a frame this small whether it is read or
    // not.
    //
    // The waits of the adapter are on tokio's clock: paused, it moves on
    // only when nothing else is left to do. The retry is due on the clock
    // of the runtime, which only the test moves.
    //
    // The adapter exists on Unix only. Elsewhere it refuses the receipt at
    // once, which is not a wait that runs out, so nothing is counted.
    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn a_receipt_that_the_adapter_of_a_claude_sender_does_not_write_in_time_is_counted_and_passed_on_again(
    ) {
        use super::json;
        // What the paused clock of tokio does with a wait: it ends once all
        // that can run has run.
        async fn all_else_has_run() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let mut rt = runtime();
        let clock = crate::clock::Clock::manual_for_test();
        clock.resume_at(1_000_000);
        Arc::get_mut(&mut rt).unwrap().clock = clock;
        let sent_at = rt.clock.now_ms();
        {
            let mut state = rt.state.lock().unwrap();
            state
                .admit("to-claude", "claude/sender", "pi/target", true, sent_at)
                .unwrap();
            let delivery = state.messages.get_mut("to-claude").unwrap();
            delivery.outbound_link = Some(TEST_LINK);
            delivery.origin_endpoint = Some(json!({"id":"claude/sender","harness":"claude"}));
            assert!(
                delivery.remote_native && delivery.reply_link.is_none(),
                "not what a send of a Claude session to another device is recorded as"
            );
        }
        let receipt = json!({"message_id":"to-claude","from":"pi/target","status":"delivered"});
        super::handle_mesh_receipt(&rt, TEST_LINK, &receipt).await;
        assert_eq!(
            rt.state.lock().unwrap().mesh.report()["receiptsDropped"],
            dropped_receipts(&[("nativeTimeout", 1)])
        );
        // The session is still owed the status, and it is due again in a
        // second.
        assert_eq!(
            owed_to_claude(&rt),
            ("delivered".to_string(), true, false, sent_at + 1_000)
        );
        let maintenance = tokio::spawn({
            let rt = rt.clone();
            async move { rt.maintenance().await }
        });
        all_else_has_run().await;
        assert!(
            !owed_to_claude(&rt).2,
            "the status was passed on again before it was due"
        );
        // That second passes. Maintenance hands the status to the adapter
        // again, which waits for the reply alias as before.
        rt.clock.manual().unwrap().advance(1_000);
        all_else_has_run().await;
        assert_eq!(
            owed_to_claude(&rt),
            ("delivered".to_string(), true, true, sent_at + 1_000),
            "maintenance did not pass on again a status the adapter was late with"
        );
        // The adapter gives up its wait, and the status is due once more,
        // later than the first time.
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(
            owed_to_claude(&rt),
            ("delivered".to_string(), true, false, sent_at + 3_000)
        );
        rt.closing.send_replace(true);
        maintenance.await.unwrap();
    }

    #[tokio::test]
    async fn saturated_receipt_lane_does_not_close_a_healthy_link() {
        use super::{json, Message};
        let (rt, local, temp) = root_runtime();
        up(&rt);
        let mut plugin = add_session(&rt, "pi/stalled");
        {
            let mut state = rt.state.lock().unwrap();
            state
                .admit("mid", "pi/stalled", "pi/target", true, rt.clock.now_ms())
                .unwrap();
            state.messages.get_mut("mid").unwrap().outbound_link = Some(TEST_LINK);
        }
        // The burst is two more than the lane holds.
        let burst = super::RECEIPT_LANE + 2;
        let (inbound, rx) = tokio::sync::mpsc::channel(burst + 2);
        let stream = Box::pin(futures_util::stream::unfold(rx, |mut rx| async {
            rx.recv().await.map(|msg| (Ok(msg), rx))
        }));
        let (task, mut out) = drive_test_socket(&rt, local, new_work(&rt), stream);
        let receipt = text(
            json!({"type":"receipt","message_id":"mid","from":"pi/target","status":"delivered"}),
        );
        inbound.send(receipt.clone()).await.unwrap();
        let stalled = tokio::time::timeout(Duration::from_secs(1), plugin.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stalled.value["status"], "delivered");
        // Hold the write ACK so the receipt worker cannot drain its lane.
        let stalled_ack = stalled.written.unwrap();
        for _ in 0..burst {
            inbound.try_send(receipt.clone()).unwrap();
        }
        inbound
            .try_send(text(json!({"type":"status","id":"after-burst"})))
            .unwrap();
        let response = socket_text_until(&mut out, |v| v["id"] == "after-burst").await;
        assert_eq!(response["type"], "status", "{response}");
        assert!(rt.state.lock().unwrap().mesh.peer_up(&TEST_PEER));
        inbound.send(Message::Close(None)).await.unwrap();
        task.await.unwrap();
        drop(stalled_ack);
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn webhook_conflict_with_outcome_unknown_in_id_is_refused() {
        use super::json;
        let mut rt = runtime();
        Arc::get_mut(&mut rt)
            .unwrap()
            .cfg
            .endpoints
            .push(crate::intercom::config::Endpoint {
                name: "hook".into(),
                url: "http://127.0.0.1:1".into(),
                secret: "secret".into(),
                auth: "hmac".into(),
                relay_plaintext: false,
            });
        up(&rt);
        let poisoned_id = "peer-controlled outcome unknown";
        {
            let mut state = rt.state.lock().unwrap();
            state.links.insert(TEST_LINK).connection.writer = Some(tokio::sync::mpsc::channel(1).0);
            state.remember_injection(poisoned_id, "webhook/other", None);
        }
        let send = json!({"type":"send","id":"conflict","message_id":poisoned_id,"to":"webhook/hook","body":"body"});
        let response = super::handle_mesh_send(
            &rt,
            TEST_LINK,
            1,
            &send,
            &new_work(&rt).deliveries,
            &mut None,
        )
        .await;
        assert_eq!(response["code"], "refused", "{response}");
        assert!(response["message"]
            .as_str()
            .unwrap()
            .starts_with("injection identity conflict:"));
    }

    #[tokio::test]
    async fn mesh_webhook_retry_reports_a_carried_unknown_outcome() {
        let mut rt = runtime();
        Arc::get_mut(&mut rt)
            .unwrap()
            .cfg
            .endpoints
            .push(crate::intercom::config::Endpoint {
                name: "hook".into(),
                url: "http://127.0.0.1:1".into(),
                secret: "secret".into(),
                auth: "hmac".into(),
                relay_plaintext: false,
            });
        let id = LinkId::Mesh([1; 32]);
        let (writer, mut receipts) = tokio::sync::mpsc::channel(1);
        {
            let mut state = rt.state.lock().unwrap();
            let connection = &mut state.links.insert(id).connection;
            connection.generation = 1;
            connection.writer = Some(writer);
            state.remember_injection(
                "mid",
                "webhook/hook",
                Some("injection outcome unknown: cancelled".into()),
            );
        }
        let work = new_work(&rt);
        let (out, mut outgoing) = tokio::sync::mpsc::channel(1);
        assert!(super::dispatch_frame(&rt, &out, id, 1, &work.deliveries,
            super::json!({"type":"send","id":"retry","to":"webhook/hook","message_id":"mid","body":"body"}),
        ).await.is_ok());
        let ack = socket_text_until(&mut outgoing, |frame| frame["id"] == "retry").await;
        assert_eq!(ack["status"], "accepted", "{ack}");
        assert_eq!(ack["last_hop"], "unencrypted", "{ack}");
        let receipt = tokio::time::timeout(Duration::from_secs(1), receipts.recv())
            .await
            .unwrap()
            .unwrap()
            .value;
        assert_eq!(receipt["status"], "unknown", "{receipt}");
    }

    #[tokio::test]
    async fn mesh_send_refuses_as_before_routing() {
        let rt = runtime();
        let id = LinkId::Mesh([1; 32]);
        rt.state.lock().unwrap().links.insert(id);
        let response = super::handle_mesh_send(
            &rt,
            id,
            1,
            &super::json!({"type":"send","as":null,"to":"pi/no-target","message_id":"mid"}),
            &super::engine::delivery_lanes(&rt),
            &mut None,
        )
        .await;
        assert_eq!(response["code"], "refused", "{response}");
    }

    fn first_member(rt: &Shared, temp: &std::path::Path) -> super::identity::LoadedMesh {
        let member_cfg = Config {
            state_dir: temp.join("peer"),
            ..Config::default()
        };
        std::fs::create_dir(&member_cfg.state_dir).unwrap();
        let now = rt.clock.now_ms();
        let invite = super::super::commands::invite(&rt.cfg, Some("1h"), false, now)
            .unwrap()
            .stdout;
        super::super::commands::join(&member_cfg, &invite, Some("peer"), now).unwrap();
        let super::MeshIdentity::Ready(loaded) =
            super::load_mesh(&member_cfg.state_dir.join("mesh"))
        else {
            panic!("peer credential missing");
        };
        *loaded
    }

    // An in-process socket boundary: read queued frames and optionally stall
    // while flushing a Close after successful credential text writes.
    #[derive(Default)]
    struct RenewalSocket {
        incoming: std::collections::VecDeque<super::Message>,
        sent: Vec<super::Message>,
        stall_close: bool,
        pending_read: bool,
        close_started: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl futures_util::Stream for RenewalSocket {
        type Item = Result<super::Message, tokio_tungstenite::tungstenite::Error>;
        fn poll_next(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            match self.incoming.pop_front() {
                Some(message) => std::task::Poll::Ready(Some(Ok(message))),
                None if self.pending_read => std::task::Poll::Pending,
                None => std::task::Poll::Ready(None),
            }
        }
    }

    impl futures_util::Sink<super::Message> for RenewalSocket {
        type Error = tokio_tungstenite::tungstenite::Error;

        fn poll_ready(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn start_send(
            mut self: std::pin::Pin<&mut Self>,
            frame: super::Message,
        ) -> Result<(), Self::Error> {
            self.sent.push(frame);
            Ok(())
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            if self.stall_close && self.sent.last().is_some_and(super::Message::is_close) {
                if let Some(started) = self.close_started.take() {
                    let _ = started.send(());
                }
                std::task::Poll::Pending
            } else {
                std::task::Poll::Ready(Ok(()))
            }
        }

        fn poll_close(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            self.poll_flush(cx)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn mesh_session_stop_bounds_a_stalled_close_flush() {
        let (rt, local, temp) = root_runtime();
        up(&rt);
        let work = new_work(&rt);
        let (close_started, close_seen) = tokio::sync::oneshot::channel();
        let socket = RenewalSocket {
            stall_close: true,
            pending_read: true,
            close_started: Some(close_started),
            ..Default::default()
        };
        let admitted = super::super::handshake::Admitted {
            traffic: Default::default(),
            peer_spki: vec![],
            peer_name: "trusted".into(),
            kind: super::CredentialKind::First,
            credential_not_after: u64::MAX,
            direction: super::Direction::Inbound,
            renewal_only: false,
            presented: vec![],
            wire2: false,
            tls_kx: String::new(),
        };
        let session = super::session(
            rt.clone(),
            TEST_LINK,
            socket,
            TEST_PEER,
            "trusted".into(),
            1,
            local,
            admitted,
            false,
            None,
            None,
            None,
            &work,
            super::pushes(),
            None,
        );
        tokio::pin!(session);
        assert!(futures_util::poll!(&mut session).is_pending());
        assert!(rt
            .state
            .lock()
            .unwrap()
            .links
            .get(TEST_LINK)
            .connection
            .writer
            .is_some());
        rt.stop.send_replace(true);
        let (done, close) = tokio::join!(
            tokio::time::timeout(
                super::CLOSE_FLUSH_TIMEOUT + Duration::from_millis(20),
                &mut session
            ),
            tokio::time::timeout(super::CLOSE_FLUSH_TIMEOUT, close_seen),
        );
        assert!(
            matches!(close, Ok(Ok(()))),
            "stop did not attempt to flush a Close"
        );
        assert!(done.is_ok(), "stop waited beyond the bounded Close grace");
        assert!(!rt.state.lock().unwrap().mesh.peer_up(&TEST_PEER));
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn renewal_protocol_close_respects_write_timeout() {
        let (rt, local, temp) = root_runtime();
        let peer = first_member(&rt, &temp);
        let spki = peer.device.spki();
        let credential = super::RootAuthority::load(local.identity_dir())
            .unwrap()
            .admit_first(
                peer.presentation.as_bytes(),
                spki,
                rt.clock.now_ms(),
                60_000,
            )
            .unwrap();
        let admitted = super::super::handshake::Admitted {
            traffic: Default::default(),
            peer_spki: spki.to_vec(),
            peer_name: "peer".into(),
            kind: super::CredentialKind::Member,
            credential_not_after: u64::MAX,
            direction: super::Direction::Inbound,
            renewal_only: true,
            presented: credential.as_bytes().to_vec(),
            wire2: false,
            tls_kx: String::new(),
        };
        for bad_frame in [
            super::Message::Binary(vec![1].into()),
            text(super::json!({"type":"send"})),
        ] {
            let mut socket = RenewalSocket {
                incoming: [bad_frame].into(),
                stall_close: true,
                ..Default::default()
            };
            let finished = tokio::time::timeout(
                super::WRITE_TIMEOUT + Duration::from_secs(1),
                super::send_renewal_credential(&rt, &local, &admitted, &mut socket),
            )
            .await;
            assert_eq!(socket.sent.len(), 2, "expected only credential and Close");
            assert!(socket.sent[0].to_text().unwrap().contains("credential"));
            assert!(
                matches!(&socket.sent[1], super::Message::Close(Some(frame)) if frame.code == super::CloseCode::Protocol)
            );
            assert!(
                finished.is_ok(),
                "protocol Close blocked past WRITE_TIMEOUT"
            );
        }
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn renewal_receive_tolerates_snapshot_before_credential() {
        let (root_rt, root, temp) = root_runtime();
        let peer = first_member(&root_rt, &temp);
        let first_not_after = peer.not_after;
        let credential = super::RootAuthority::load(root.identity_dir())
            .unwrap()
            .admit_first(
                peer.presentation.as_bytes(),
                peer.device.spki(),
                root_rt.clock.now_ms(),
                super::DEFAULT_MEMBER_VALIDITY_MS,
            )
            .unwrap();
        let member = super::LocalIdentity::from_loaded(peer);
        let dir = member.identity_dir().to_path_buf();
        let rt = runtime();
        rt.state.lock().unwrap().mesh.live_identity =
            Some(Arc::new(std::sync::RwLock::new(member)));
        let mut socket = RenewalSocket {
            incoming: [
                text(super::json!({"type":"snapshot","sessions":[{"id":"pi/ignored"}]})),
                text(super::json!({"type":"credential","v":1,"credential":super::base64_encode(credential.as_bytes())})),
            ].into(),
            ..Default::default()
        };
        super::receive_renewal_credential(&rt, &mut socket).await;
        let super::MeshIdentity::Ready(stored) = super::load_mesh(&dir) else {
            panic!("peer identity disappeared");
        };
        assert_eq!(
            stored.kind,
            super::CredentialKind::Member,
            "snapshot prevented renewal"
        );
        assert!(stored.not_after > first_not_after);
        assert_eq!(stored.presentation.as_bytes(), credential.as_bytes());
        assert!(
            matches!(&socket.sent[..], [super::Message::Close(Some(frame))] if frame.code == super::CloseCode::Normal)
        );
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn first_retry_keeps_the_exact_newer_renewed_credential_in_cache_and_bundle() {
        let (rt, local, temp) = root_runtime();
        let peer = first_member(&rt, &temp);
        let presented = peer.presentation.as_bytes().to_vec();
        let spki = peer.device.spki();
        let fp = super::fingerprint(spki);
        let admitted = super::super::handshake::Admitted {
            traffic: Default::default(),
            peer_spki: spki.to_vec(),
            peer_name: "peer".into(),
            kind: super::CredentialKind::First,
            credential_not_after: peer.not_after,
            direction: super::Direction::Inbound,
            renewal_only: false,
            presented,
            wire2: false,
            tls_kx: String::new(),
        };
        let original = super::authorize_at_root(&rt, &local, &admitted)
            .await
            .unwrap()
            .unwrap();
        let dir = local.identity_dir();
        let renewed = super::RootAuthority::load(dir)
            .unwrap()
            .issue_for(
                spki,
                rt.clock.now_ms() + 1,
                super::DEFAULT_MEMBER_VALIDITY_MS * 2,
            )
            .unwrap();
        super::store_issued(dir, &fp, renewed.as_bytes()).unwrap();
        super::remember_issued(&rt, &fp, renewed.as_bytes());
        let retry = super::authorize_at_root(&rt, &local, &admitted)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(original.as_bytes(), renewed.as_bytes());
        assert_eq!(
            retry.as_bytes(),
            original.as_bytes(),
            "First retry must stay idempotent"
        );
        assert!(
            super::load_issued(dir)[&fp] == renewed.as_bytes(),
            "First retry replaced the issued cache"
        );
        assert!(
            rt.state.lock().unwrap().mesh.bundle[&fp] == renewed.as_bytes(),
            "First retry replaced the credential bundle"
        );
        std::fs::remove_dir_all(temp).unwrap();
    }

    // Regression: an invite wakes the renewal round. A CLI revocation can
    // land while that round is installing the root's own credential.
    #[tokio::test]
    async fn renewal_leaves_a_concurrent_revocation_for_the_running_mesh() {
        let (rt, local, temp) = root_runtime();
        let peer = first_member(&rt, &temp);
        let now = rt.clock.now_ms();
        let dir = local.identity_dir();
        let mut root = super::RootAuthority::load(dir).unwrap();
        root.admit_first(
            peer.presentation.as_bytes(),
            peer.device.spki(),
            now,
            60_000,
        )
        .unwrap();
        let renewal = root
            .issue_for(
                local.device_spki(),
                now,
                super::DEFAULT_MEMBER_VALIDITY_MS * 2,
            )
            .unwrap();
        // The stamp has millisecond resolution, even on a fast filesystem.
        std::fs::File::options()
            .write(true)
            .open(dir.join("mesh-membership.bin"))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1))
            .unwrap();
        up(&rt);
        {
            let mut state = rt.state.lock().unwrap();
            state.links.get_mut(TEST_LINK).mesh_peer_spki = peer.device.spki().to_vec();
            state.mesh.is_root = true;
            state.mesh.live_identity = Some(Arc::new(std::sync::RwLock::new(local.clone())));
            state.mesh.stamp = super::mesh_dir_stamp(dir);
        }
        super::write_membership_under_gate(&rt, dir, || {
            super::RootAuthority::load(dir)?.revoke(peer.device.spki())?;
            super::install_own_member(
                dir,
                local.root_spki(),
                local.device_spki(),
                renewal.as_bytes(),
                now,
                0,
            )
        })
        .unwrap();
        assert!(
            super::take_registry_change(&rt).await,
            "renewal and revocation together restarted the listener"
        );
        let state = rt.state.lock().unwrap();
        assert!(
            !state.mesh.peer_up(&TEST_PEER),
            "renewal hid the revocation"
        );
        assert_eq!(state.mesh.stamp, super::mesh_dir_stamp(dir));
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn registry_write_does_not_hide_an_external_revocation_mid_write() {
        use super::{mesh_dir_stamp, RootAuthority};
        let (rt, local, temp) = root_runtime();
        let peer = first_member(&rt, &temp);
        let now = rt.clock.now_ms();
        let dir = local.identity_dir();
        let mut root = RootAuthority::load(dir).unwrap();
        root.admit_first(
            peer.presentation.as_bytes(),
            peer.device.spki(),
            now,
            60_000,
        )
        .unwrap();
        up(&rt);
        let previous = mesh_dir_stamp(dir);
        {
            let mut state = rt.state.lock().unwrap();
            state.links.insert(TEST_LINK).mesh_peer_spki = peer.device.spki().to_vec();
            state.mesh.stamp = previous.clone();
        }
        super::write_registry_under_gate(&rt, dir, || {
            // Both writes land after the daemon takes its initial disk stamp.
            let mut external = RootAuthority::load(dir).unwrap();
            external.revoke(peer.device.spki()).unwrap();
            root.issue_for(local.device_spki(), now + 10, 120_000)
        })
        .unwrap();
        assert!(RootAuthority::load(dir)
            .unwrap()
            .is_revoked(peer.device.spki())
            .unwrap());
        assert_eq!(rt.state.lock().unwrap().mesh.stamp, previous);
        assert_ne!(mesh_dir_stamp(dir), previous);
        std::fs::remove_dir_all(temp).unwrap();
    }

    /// A mesh that goes inactive has no listener, and says so: the address
    /// its listener was bound to does not outlast it.
    #[test]
    fn an_inactive_mesh_has_no_bound_listener() {
        let rt = runtime();
        let bound = crate::intercom::mesh::net::Bound {
            addr: "127.0.0.1:7447".parse().unwrap(),
            takes_v4: false,
        };
        rt.state.lock().unwrap().mesh.bound = Some(bound);
        super::set_inactive(&rt, "absent");
        assert!(rt.state.lock().unwrap().mesh.bound.is_none());
    }

    /// A link is ended once, and whoever ends it is told whether it was
    /// there: the root logs the links it closed, and no others.
    #[test]
    fn ending_a_link_says_whether_the_device_had_one() {
        let rt = runtime();
        up(&rt);
        let mut state = rt.state.lock().unwrap();
        assert!(
            !super::end_link(&mut state, [9; 32]),
            "a device without a link had one ended"
        );
        assert!(super::end_link(&mut state, TEST_PEER) && !state.mesh.peer_up(&TEST_PEER));
        assert!(
            !super::end_link(&mut state, TEST_PEER),
            "a link was ended twice"
        );
    }

    /// The root takes a registry that another process wrote, and keeps its
    /// mesh running. It does not take another identity for one: a mesh
    /// directory that holds other keys, and whose credential and root key
    /// files have the times and lengths of the ones it replaced.
    #[tokio::test]
    async fn only_a_change_of_the_registry_alone_is_taken_without_a_new_start() {
        let (rt, local, temp) = root_runtime();
        let dir = local.identity_dir();
        {
            let mut state = rt.state.lock().unwrap();
            state.mesh.stamp = super::mesh_dir_stamp(dir);
            state.mesh.is_root = true;
            state.mesh.live_identity = Some(Arc::new(std::sync::RwLock::new(local.clone())));
        }
        let before = super::mesh_dir_stamp(dir);
        super::super::commands::invite(&rt.cfg, Some("1h"), false, rt.clock.now_ms()).unwrap();
        assert_ne!(super::mesh_dir_stamp(dir), before);
        assert!(
            super::take_registry_change(&rt).await,
            "an invite was not taken as a change of the registry"
        );
        assert_eq!(
            rt.state.lock().unwrap().mesh.stamp,
            super::mesh_dir_stamp(dir)
        );

        // Another root of the same name: its files are as long as these.
        let other = Config {
            state_dir: temp.join("other"),
            ..Config::default()
        };
        std::fs::create_dir(&other.state_dir).unwrap();
        super::super::commands::create(&other, Some("root"), rt.clock.now_ms()).unwrap();
        let taken = rt.state.lock().unwrap().mesh.stamp.clone();
        for name in [
            "mesh-device.pk8",
            "mesh-membership.bin",
            "mesh-root.pk8",
            "mesh-registry.json",
        ] {
            let modified = std::fs::metadata(dir.join(name))
                .unwrap()
                .modified()
                .unwrap();
            std::fs::copy(other.state_dir.join("mesh").join(name), dir.join(name)).unwrap();
            let kept = if name == "mesh-registry.json" {
                modified + Duration::from_millis(5)
            } else {
                modified
            };
            std::fs::File::options()
                .write(true)
                .open(dir.join(name))
                .unwrap()
                .set_modified(kept)
                .unwrap();
        }
        let replaced = super::mesh_dir_stamp(dir);
        assert!(
            replaced != taken && super::own_registry_write(&taken, &replaced),
            "the stamp tells the two identities apart"
        );
        assert!(
            !super::take_registry_change(&rt).await,
            "another identity was taken for a change of the registry"
        );
        assert_eq!(rt.state.lock().unwrap().mesh.stamp, taken);
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn mesh_reload_notices_late_root_key_after_membership() {
        let (root_rt, root, temp) = root_runtime();
        let peer = first_member(&root_rt, &temp);
        let authority = super::RootAuthority::load(root.identity_dir()).unwrap();
        let backup = authority.export_root("backup passphrase").unwrap();
        super::identity::restore_root(
            &peer.dir,
            &backup,
            "backup passphrase",
            "ignored",
            root_rt.clock.now_ms(),
            60_000,
        )
        .unwrap();
        let mut peer_rt = runtime();
        Arc::get_mut(&mut peer_rt).unwrap().cfg.state_dir = temp.join("peer");
        let key = peer.dir.join("mesh-root.pk8");
        let staged = temp.join("staged-root-key");
        std::fs::rename(&key, &staged).unwrap();

        let before = super::load_snapshot(&peer_rt.cfg);
        assert_eq!(before.kind, Some(super::CredentialKind::Member));
        assert!(!before.is_root);
        let mut stop = peer_rt.stop.subscribe();
        let reload = super::wait_stamp_or_stop(&peer_rt, &mut stop, &before.stamp);
        tokio::pin!(reload);
        assert!(futures_util::poll!(&mut reload).is_pending());
        std::fs::rename(&staged, &key).unwrap();
        tokio::time::timeout(Duration::from_secs(1), &mut reload)
            .await
            .expect("root-key publication never triggered reload");
        let after = super::load_snapshot(&peer_rt.cfg);
        assert!(after.is_root);
        assert!(!super::own_registry_write(&before.stamp, &after.stamp));
        assert!(!super::own_membership_write(&before.stamp, &after.stamp));
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn member_replaces_first_even_when_it_expires_earlier() {
        for validity in [60_000, 3_600_000, 7_200_000] {
            let (root_rt, root, temp) = root_runtime();
            let peer = first_member(&root_rt, &temp);
            let now = root_rt.clock.now_ms();
            let mut authority = super::RootAuthority::load(root.identity_dir()).unwrap();
            let member = authority
                .admit_first(
                    peer.presentation.as_bytes(),
                    peer.device.spki(),
                    now,
                    validity,
                )
                .unwrap();
            let mut rt = runtime();
            Arc::get_mut(&mut rt).unwrap().cfg.state_dir = temp.join("peer");
            let first = super::load_snapshot(&rt.cfg);
            {
                let mut state = rt.state.lock().unwrap();
                state.mesh.local_kind = Some("first".into());
                state.mesh.local_not_after = first.not_after;
                state.mesh.live_identity =
                    Some(Arc::new(std::sync::RwLock::new(first.local.unwrap())));
            }
            let frame = super::json!({"v":1,"credential":super::base64_encode(member.as_bytes())});
            super::handle_own_credential(&rt, &frame).await;
            let snapshot = super::load_snapshot(&rt.cfg);
            assert_eq!(
                snapshot.kind,
                Some(super::CredentialKind::Member),
                "validity {validity}"
            );
            assert_eq!(snapshot.not_after, Some(now + validity));
            std::fs::remove_dir_all(temp).unwrap();
        }
    }

    #[tokio::test]
    async fn presentation_only_extends_with_a_live_member_credential() {
        use super::{base64_encode, json, RootAuthority};
        let (rt, local, temp) = root_runtime();
        let peer = first_member(&rt, &temp);
        let now = rt.clock.now_ms();
        let mut root = RootAuthority::load(local.identity_dir()).unwrap();
        let member = root
            .admit_first(
                peer.presentation.as_bytes(),
                peer.device.spki(),
                now,
                60_000,
            )
            .unwrap();
        let later = root
            .issue_for(peer.device.spki(), now + 1, 120_000)
            .unwrap();
        up(&rt);
        {
            let mut state = rt.state.lock().unwrap();
            state.mesh.live_identity = Some(Arc::new(std::sync::RwLock::new(local)));
            state.mesh.is_root = true;
            let link = state.links.insert(TEST_LINK);
            link.mesh_peer_spki = peer.device.spki().to_vec();
            link.connection.peer_not_after = now;
            link.connection.writer = Some(tokio::sync::mpsc::channel(1).0);
        }
        let frame =
            |bytes: &[u8]| json!({"type":"presentation","v":1,"presentation":base64_encode(bytes)});
        let expiry = || {
            rt.state
                .lock()
                .unwrap()
                .links
                .get(TEST_LINK)
                .connection
                .peer_not_after
        };
        super::handle_presentation(&rt, TEST_LINK, 1, &frame(member.as_bytes())).await;
        assert_eq!(
            expiry(),
            now + 60_000,
            "valid Member did not extend the link"
        );
        super::handle_presentation(&rt, TEST_LINK, 1, &frame(peer.presentation.as_bytes())).await;
        let after_first = expiry();
        // Reset between disallowed presentations so a wrongly accepted First
        // cannot mask a revoked Member's attempted extension.
        rt.state
            .lock()
            .unwrap()
            .links
            .insert(TEST_LINK)
            .connection
            .peer_not_after = now + 60_000;
        root.revoke(peer.device.spki()).unwrap();
        super::handle_presentation(&rt, TEST_LINK, 1, &frame(later.as_bytes())).await;
        assert_eq!(
            (after_first, expiry()),
            (now + 60_000, now + 60_000),
            "First or revoked Member extended the link"
        );
        std::fs::remove_dir_all(temp).unwrap();
    }

    /// Frames handed to a test session one at a time.
    fn frame_feed() -> (
        tokio::sync::mpsc::UnboundedSender<super::Message>,
        impl futures_util::Stream<
                Item = Result<super::Message, tokio_tungstenite::tungstenite::Error>,
            > + Unpin
            + Send
            + 'static,
    ) {
        let (feed, mut frames) = tokio::sync::mpsc::unbounded_channel();
        (
            feed,
            futures_util::stream::poll_fn(move |cx| {
                frames.poll_recv(cx).map(|frame| frame.map(Ok))
            }),
        )
    }

    /// Wait until the session has handled every credential and idle frame fed
    /// so far: they share one ordered lane, which answers this request last.
    async fn handled(
        feed: &tokio::sync::mpsc::UnboundedSender<super::Message>,
        outgoing: &mut tokio::sync::mpsc::Receiver<super::Message>,
        step: &str,
    ) {
        feed.send(text(super::json!({
            "type":"idle_subscribe", "id":step, "session_id":"pi/none", "watcher":"pi/nobody",
            "subscription_id":"not-a-subscription"
        })))
        .unwrap();
        socket_text_until(outgoing, |frame| frame["id"] == step).await;
    }

    #[tokio::test]
    async fn presentation_on_a_replaced_connection_can_only_raise_the_expiry_of_the_link() {
        use super::{base64_encode, json, RootAuthority};
        let (rt, local, temp) = root_runtime();
        let peer = first_member(&rt, &temp);
        let spki = peer.device.spki().to_vec();
        let now = rt.clock.now_ms();
        let mut root = RootAuthority::load(local.identity_dir()).unwrap();
        let member = root
            .admit_first(peer.presentation.as_bytes(), &spki, now, 60_000)
            .unwrap();
        let longer = root.issue_for(&spki, now, 120_000).unwrap();
        let longest = root.issue_for(&spki, now, 180_000).unwrap();
        up(&rt);
        {
            let mut state = rt.state.lock().unwrap();
            state.mesh.live_identity = Some(Arc::new(std::sync::RwLock::new(local.clone())));
            state.mesh.is_root = true;
            let link = state.links.insert(TEST_LINK);
            link.mesh_peer_spki = spki.clone();
            link.connection.peer_not_after = now;
            link.connection.writer = Some(tokio::sync::mpsc::channel(1).0);
            // Connection 1 is in use. Connection 2 was replaced and is still read.
            link.connection.drain(2);
        }
        let (feed, incoming) = frame_feed();
        let (session, mut outgoing) = drive_test_generation(&rt, local, new_work(&rt), 2, incoming);
        let present = |bytes: &[u8]| {
            text(json!({"type":"presentation","v":1,"presentation":base64_encode(bytes)}))
        };
        let expiry = || {
            rt.state
                .lock()
                .unwrap()
                .links
                .get(TEST_LINK)
                .connection
                .peer_not_after
        };

        feed.send(present(longer.as_bytes())).unwrap();
        handled(&feed, &mut outgoing, "longer").await;
        assert_eq!(
            expiry(),
            now + 120_000,
            "a renewed credential did not extend the link in use"
        );

        feed.send(present(member.as_bytes())).unwrap();
        handled(&feed, &mut outgoing, "shorter").await;
        assert_eq!(
            expiry(),
            now + 120_000,
            "an older credential shortened the link in use"
        );

        feed.send(present(peer.presentation.as_bytes())).unwrap();
        feed.send(present(b"not a credential")).unwrap();
        handled(&feed, &mut outgoing, "unverified").await;
        assert_eq!(
            expiry(),
            now + 120_000,
            "a First or unverifiable presentation changed the link in use"
        );

        root.revoke(&spki).unwrap();
        feed.send(present(longest.as_bytes())).unwrap();
        handled(&feed, &mut outgoing, "revoked").await;
        assert_eq!(
            expiry(),
            now + 120_000,
            "a revoked member extended the link in use"
        );

        session.abort();
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn credential_on_a_replaced_connection_is_installed_only_if_newer() {
        use super::{base64_encode, json, RootAuthority};
        let (root_rt, root, temp) = root_runtime();
        let peer = first_member(&root_rt, &temp);
        let dir = peer.dir.clone();
        let now = root_rt.clock.now_ms();
        let mut authority = RootAuthority::load(root.identity_dir()).unwrap();
        let member = authority
            .admit_first(
                peer.presentation.as_bytes(),
                peer.device.spki(),
                now,
                60_000,
            )
            .unwrap();
        let newer = authority
            .issue_for(peer.device.spki(), now, 120_000)
            .unwrap();
        // This daemon is the member. Connection 1 to the root is in use;
        // connection 2 was replaced and is still read.
        let mut rt = runtime();
        Arc::get_mut(&mut rt).unwrap().cfg.state_dir = temp.join("peer");
        let first = super::load_snapshot(&rt.cfg);
        let local = first.local.unwrap();
        up(&rt);
        {
            let mut state = rt.state.lock().unwrap();
            state.mesh.local_kind = Some("first".into());
            state.mesh.local_not_after = first.not_after;
            state.mesh.live_identity = Some(Arc::new(std::sync::RwLock::new(local.clone())));
            let link = state.links.insert(TEST_LINK);
            link.mesh_peer_spki = root.device_spki().to_vec();
            link.connection.writer = Some(tokio::sync::mpsc::channel(1).0);
            link.connection.drain(2);
        }
        let (feed, incoming) = frame_feed();
        let (session, mut outgoing) = drive_test_generation(&rt, local, new_work(&rt), 2, incoming);
        let credential = |bytes: &[u8]| {
            text(json!({"type":"credential","v":1,"credential":base64_encode(bytes)}))
        };
        let installed = || {
            let super::MeshIdentity::Ready(stored) = super::load_mesh(&dir) else {
                panic!("member identity disappeared");
            };
            stored.presentation.as_bytes().to_vec()
        };

        feed.send(credential(newer.as_bytes())).unwrap();
        handled(&feed, &mut outgoing, "newer").await;
        assert!(
            installed() == newer.as_bytes(),
            "a renewed credential was not installed"
        );
        assert_eq!(
            rt.state.lock().unwrap().mesh.local_kind.as_deref(),
            Some("member")
        );

        feed.send(credential(member.as_bytes())).unwrap();
        feed.send(credential(b"not a credential")).unwrap();
        handled(&feed, &mut outgoing, "older").await;
        assert!(
            installed() == newer.as_bytes(),
            "an older or unverifiable credential replaced a newer one"
        );

        session.abort();
        std::fs::remove_dir_all(temp).unwrap();
    }

    /// The test link after a newer connection replaced its first one, which
    /// has a written request open: connection 2 is in use, 1 is still read.
    fn replaced_link(rt: &Shared) -> tokio::sync::oneshot::Receiver<super::Value> {
        let (reply, waiter) = tokio::sync::oneshot::channel();
        let mut state = rt.state.lock().unwrap();
        state.mesh.force_up(TEST_PEER, TEST_LINK);
        state.mesh.live_sockets = 1;
        let link = state.links.insert(TEST_LINK);
        link.mesh_raw_name = "trusted".into();
        link.mesh_label = "trusted".into();
        // The peer's address is configured, so its link outlives a connection.
        link.mesh_configured.insert("peer.example:1".into());
        link.connection.generation = 1;
        link.connection.writer = Some(tokio::sync::mpsc::channel(1).0);
        link.connection.directory = vec![super::json!({"id":"pi/peer"})];
        link.connection.pending.insert((1, "written".into()), reply);
        link.connection.written.insert((1, "written".into()));
        // What admission does when the device's next connection wins.
        super::supersede(&mut state, TEST_LINK);
        let link = state.links.insert(TEST_LINK);
        link.connection.generation = 2;
        link.connection.writer = Some(tokio::sync::mpsc::channel(1).0);
        state.mesh.arbitration.insert(
            TEST_PEER,
            super::Arbitration {
                generation: 2,
                direction: super::Direction::Inbound,
                started_ms: 0,
                id: TEST_LINK,
            },
        );
        state.mesh.live_sockets += 1;
        state.mesh.mesh_links = state.links.mesh_count();
        waiter
    }

    /// Whether connection 1 and connection 2 of the test link are served,
    /// the peer's sessions are listed, and the link's counters.
    fn link_standing(rt: &Shared) -> ([bool; 2], bool, (u64, usize, bool)) {
        let served = [1, 2].map(|generation| super::serves(rt, TEST_LINK, TEST_PEER, generation));
        let state = rt.state.lock().unwrap();
        (
            served,
            !state.links.directory_rows().is_empty(),
            (
                state.mesh.live_sockets,
                state.mesh.mesh_links,
                state.mesh.peer_up(&TEST_PEER),
            ),
        )
    }

    #[test]
    fn link_ending_first_leaves_no_connection_served() {
        let rt = runtime();
        let mut waiter = replaced_link(&rt);
        assert_eq!(link_standing(&rt), ([true, true], true, (1, 1, true)));
        super::end_session(&rt, TEST_LINK, TEST_PEER, "trusted", 2);
        assert_eq!(
            link_standing(&rt),
            ([false, false], false, (0, 0, false)),
            "the replaced connection is still read after its link ended"
        );
        assert!(
            matches!(
                waiter.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Closed)
            ),
            "a request on the replaced connection was left open"
        );
        // The replaced connection's own session ends next and changes nothing.
        super::end_session(&rt, TEST_LINK, TEST_PEER, "trusted", 1);
        assert_eq!(link_standing(&rt), ([false, false], false, (0, 0, false)));
    }

    #[test]
    fn replaced_connection_ending_first_leaves_the_link_served() {
        let rt = runtime();
        let mut waiter = replaced_link(&rt);
        super::end_session(&rt, TEST_LINK, TEST_PEER, "trusted", 1);
        assert_eq!(
            link_standing(&rt),
            ([false, true], true, (1, 1, true)),
            "the end of the replaced connection disturbed the link in use"
        );
        assert_eq!(waiter.try_recv().unwrap()["code"], "unknown");
        super::end_session(&rt, TEST_LINK, TEST_PEER, "trusted", 2);
        assert_eq!(link_standing(&rt), ([false, false], false, (0, 0, false)));
    }

    async fn wait_for<T>(mut check: impl FnMut() -> Option<T>) -> T {
        // Only a failure waits this long. Linking over a 600 ms round trip
        // takes over 2 s, and longer on a busy host.
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Some(value) = check() {
                    return value;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("mesh condition did not converge")
    }

    async fn bound_address(rt: &Shared) -> String {
        wait_for(|| {
            rt.state
                .lock()
                .unwrap()
                .mesh
                .listener
                .strip_prefix("listening ")
                .map(str::to_owned)
        })
        .await
    }

    #[test]
    fn source_reservation_zero_limit_leaves_no_entry() {
        let rt = runtime();
        let ip = "127.0.0.1".parse().unwrap();
        assert!(super::SourceReservation::acquire_with_limit(&rt, ip, 0).is_none());
        assert!(rt.state.lock().unwrap().mesh.pending_by_ip.is_empty());
    }

    #[test]
    fn source_reservation_drop_saturates_and_releases_the_ip() {
        let rt = runtime();
        let ip = "127.0.0.1".parse().unwrap();
        let reservation = super::SourceReservation::acquire_with_limit(&rt, ip, 1).unwrap();
        assert!(super::SourceReservation::acquire_with_limit(&rt, ip, 1).is_none());
        assert_eq!(
            rt.state.lock().unwrap().mesh.pending_by_ip.insert(ip, 0),
            Some(1)
        );
        drop(reservation);
        assert!(rt.state.lock().unwrap().mesh.pending_by_ip.is_empty());
        assert!(super::SourceReservation::acquire_with_limit(&rt, ip, 1).is_some());
    }

    #[tokio::test]
    async fn listener_reaps_finished_inbound_tasks() {
        let (rt, local, temp) = root_runtime();
        let inbound = Arc::new(tokio::sync::Mutex::new(super::JoinSet::new()));
        let task = tokio::spawn(super::listener_loop(
            rt.clone(),
            local,
            "127.0.0.1:0".into(),
            inbound.clone(),
            new_work(&rt),
        ));
        let addr = bound_address(&rt).await;
        let ip: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        for _ in 0..8 {
            let tcp = super::TcpStream::connect(&addr).await.unwrap();
            wait_for(|| {
                (rt.state.lock().unwrap().mesh.pending_by_ip.get(&ip) == Some(&1)).then_some(())
            })
            .await;
            drop(tcp);
            wait_for(|| {
                (!rt.state
                    .lock()
                    .unwrap()
                    .mesh
                    .pending_by_ip
                    .contains_key(&ip))
                .then_some(())
            })
            .await;
        }
        rt.stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        let retained = inbound.lock().await.len();
        assert!(
            retained <= 1,
            "listener kept {retained} finished JoinSet tasks"
        );
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn identity_reload_releases_pending_source_slots() {
        let (mut rt, local, temp) = root_runtime();
        Arc::get_mut(&mut rt).unwrap().cfg.mesh = Some(crate::intercom::config::MeshConfig {
            listen: Some("127.0.0.1:0".into()),
            ..Default::default()
        });
        let peer = first_member(&rt, &temp);
        let peer_local = super::LocalIdentity::from_loaded(peer);
        let dir = local.identity_dir();
        let work = new_work(&rt);
        let ip: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        for attempt in 0..3 {
            {
                let mut state = rt.state.lock().unwrap();
                state.mesh.stamp = super::mesh_dir_stamp(dir);
                state.mesh.listener.clear();
            }
            let runner = tokio::spawn({
                let rt = rt.clone();
                let work = work.clone();
                let local = local.clone();
                async move { super::run(rt, local, &work).await }
            });
            let addr = bound_address(&rt).await;
            if attempt == 2 {
                let tcp = super::TcpStream::connect(&addr).await.unwrap();
                let result = super::dial_wire2(tcp, peer_local.clone(), None, rt.clock.now_ms()).await;
                if let Err(error) = result {
                    panic!("new handshake could not reserve an IP slot after reload: {error:?}");
                }
                rt.stop.send(true).unwrap();
                runner.await.unwrap();
                break;
            }
            let tcp = super::TcpStream::connect(&addr).await.unwrap();
            wait_for(|| {
                (rt.state.lock().unwrap().mesh.pending_by_ip.get(&ip) == Some(&1)).then_some(())
            })
            .await;
            // The credential file is written anew, which is more than a
            // change of the registry: the mesh starts anew for it.
            let credential = dir.join("mesh-membership.bin");
            std::fs::write(&credential, std::fs::read(&credential).unwrap()).unwrap();
            tokio::time::timeout(Duration::from_secs(2), runner)
                .await
                .unwrap()
                .unwrap();
            assert!(
                rt.state.lock().unwrap().mesh.pending_by_ip.is_empty(),
                "reload kept a pending source reservation"
            );
            drop(tcp);
        }
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn mesh_reply_to_must_be_owned_exclusively_by_its_authenticated_link() {
        use super::json;
        let rt = runtime();
        up(&rt);
        let other_id = LinkId::Mesh([8; 32]);
        let _target = add_session(&rt, "pi/target");
        {
            let mut state = rt.state.lock().unwrap();
            let link = state.links.insert(TEST_LINK);
            link.connection.writer = Some(tokio::sync::mpsc::channel(1).0);
            link.connection.directory = vec![
                json!({"id":"pi/unique"}),
                json!({"id":"pi/local"}),
                json!({"id":"pi/shared"}),
            ];
            let other = state.links.insert(other_id);
            other.connection.writer = Some(tokio::sync::mpsc::channel(1).0);
            other.connection.directory = vec![json!({"id":"pi/shared"}), json!({"id":"pi/other"})];
        }
        // A local plugin can register after the remote's snapshot was read.
        let _local = add_session(&rt, "pi/local");
        let work = new_work(&rt);
        let send = async |from| {
            super::handle_mesh_send(
                &rt,
                TEST_LINK,
                1,
                &json!({"type":"send","message_id":"mid","to":"pi/target","reply_to":from}),
                &work.deliveries,
                &mut None,
            )
            .await
        };
        assert_eq!(send("pi/unique").await["code"], "protocol");
        let mut refused = Vec::new();
        for forbidden in ["pi/other", "pi/shared", "pi/local"] {
            refused.push(send(forbidden).await["code"].clone());
        }
        assert_eq!(
            refused,
            ["refused", "refused", "refused"],
            "other owner, shared ID and local collision must all be refused"
        );
    }

    #[test]
    fn mesh_snapshot_uses_the_authenticated_machine_name() {
        use super::json;
        let rt = runtime();
        up(&rt);
        rt.state
            .lock()
            .unwrap()
            .links
            .insert(TEST_LINK)
            .connection
            .writer = Some(tokio::sync::mpsc::channel(1).0);
        super::apply_snapshot(
            &rt,
            TEST_LINK,
            1,
            json!({
                "machine_id":"forged", "sessions":[{"id":"pi/remote", "machine_id":"other", "machine_name":"impersonated"}]
            }),
        );
        let state = rt.state.lock().unwrap();
        let row = &state.links.get(TEST_LINK).connection.directory[0];
        assert_eq!(row["id"], "pi/remote");
        assert_eq!(row["machine_id"], "trusted");
        assert_eq!(row["machine_name"], "trusted");
    }

    #[test]
    fn replaced_connection_snapshot_stands_until_the_one_in_use_publishes() {
        use super::json;
        let rt = runtime();
        up(&rt);
        {
            let mut state = rt.state.lock().unwrap();
            let link = state.links.insert(TEST_LINK);
            link.connection.writer = Some(tokio::sync::mpsc::channel(1).0);
            // The peer admitted this one first; here the tie-break refused it.
            link.connection.drain(2);
        }
        let listed = || {
            let state = rt.state.lock().unwrap();
            state
                .links
                .get(TEST_LINK)
                .connection
                .directory
                .iter()
                .map(|row| row["id"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        super::apply_snapshot(&rt, TEST_LINK, 2, json!({"sessions":[{"id":"pi/first"}]}));
        assert_eq!(
            listed(),
            ["pi/first"],
            "the peer's sessions were not listed"
        );
        super::apply_snapshot(&rt, TEST_LINK, 1, json!({"sessions":[{"id":"pi/current"}]}));
        super::apply_snapshot(&rt, TEST_LINK, 2, json!({"sessions":[{"id":"pi/stale"}]}));
        assert_eq!(
            listed(),
            ["pi/current"],
            "a replaced connection overwrote the one in use"
        );
    }

    #[tokio::test]
    async fn rpc_before_send_generation_change_is_unavailable() {
        use super::json;
        let rt = runtime();
        up(&rt);
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        {
            let mut state = rt.state.lock().unwrap();
            let link = state.links.insert(TEST_LINK);
            link.connection.generation = 2;
            link.connection.writer = Some(tx);
        }
        let error =
            crate::intercom::link_rpc::call_on(&rt, TEST_LINK, json!({"type":"status"}), 1, None)
                .await
                .unwrap_err();
        assert_eq!(
            crate::intercom::link_rpc::status_from_call_error(&error),
            "unavailable",
            "{error}"
        );
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn rpc_unknown_session_and_ambiguous_settle_the_delivery() {
        use super::json;
        let rt = runtime();
        up(&rt);
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        rt.state
            .lock()
            .unwrap()
            .links
            .insert(TEST_LINK)
            .connection
            .writer = Some(tx);
        for code in ["unknown_session", "ambiguous"] {
            rt.state
                .lock()
                .unwrap()
                .admit(code, "pi/sender", "pi/remote", true, rt.clock.now_ms())
                .unwrap();
            let (reply, ()) = tokio::join!(
                crate::intercom::link_rpc::send_on(
                    &rt,
                    TEST_LINK,
                    "pi/sender",
                    "pi/remote",
                    "body",
                    "",
                    code,
                    None
                ),
                async {
                    let request = rx.recv().await.unwrap().value;
                    assert_eq!(request["type"], "send");
                    assert_eq!(request["message_id"], code);
                    super::handle_rpc_reply(
                        &rt,
                        TEST_LINK,
                        1,
                        json!({"type":"error", "id":request["id"], "rpc_reply":true, "code":code, "message":"peer routing error"}),
                    );
                }
            );
            assert_eq!(reply.unwrap()["status"], code);
            let state = rt.state.lock().unwrap();
            assert_eq!(state.messages[code].status, code, "ledger did not advance");
            assert!(
                state.messages[code].route_terminal(),
                "route did not settle: {code}"
            );
        }
    }

    #[tokio::test]
    async fn call_machine_reports_ambiguous_authenticated_labels() {
        use super::json;
        let rt = runtime();
        let links = [(TEST_LINK, "aaaaaaaa"), (LinkId::Mesh([8; 32]), "bbbbbbbb")];
        {
            let mut state = rt.state.lock().unwrap();
            for (id, fp) in links {
                let link = state.links.insert(id);
                link.mesh_raw_name = "same".into();
                link.mesh_fingerprint = fp.into();
            }
            super::restamp_mesh_labels(&mut state);
        }
        let error = crate::intercom::link_rpc::call_machine(&rt, "same", json!({"type":"status"}))
            .await
            .unwrap_err();
        assert!(error.starts_with("ambiguous machine"), "{error}");
        assert!(
            error.contains("same#aaaaaaaa") && error.contains("same#bbbbbbbb"),
            "{error}"
        );
    }

    #[test]
    fn reconnect_never_reuses_a_generation_and_ignores_its_late_snapshot() {
        let rt = runtime();
        let peer_id = [2; 32];
        let id = LinkId::Mesh(peer_id);
        let old = rt.state.lock().unwrap().mesh.allocate_generation();
        super::end_session(&rt, id, peer_id, "fingerprint", old);
        super::reset_aborted_links(&rt);
        let winner = {
            let mut state = rt.state.lock().unwrap();
            let winner = state.mesh.allocate_generation();
            let link = state.links.insert(id);
            link.connection.generation = winner;
            link.connection.writer = Some(tokio::sync::mpsc::channel(1).0);
            winner
        };
        assert!(winner > old);
        super::apply_snapshot(
            &rt,
            id,
            winner,
            super::json!({"sessions":[{"id":"pi/current"}]}),
        );
        super::apply_snapshot(&rt, id, old, super::json!({"sessions":[]}));
        let state = rt.state.lock().unwrap();
        assert_eq!(
            state.links.get(id).connection.directory[0]["id"],
            "pi/current"
        );
    }

    #[tokio::test]
    async fn only_current_enqueued_rpcs_are_settled_as_unknown() {
        use tokio::sync::{mpsc, oneshot};
        let rt = runtime();
        let peer_id = [3; 32];
        let id = LinkId::Mesh(peer_id);
        let (out, mut rx) = mpsc::channel(1);
        let (sent, unsent) = {
            let mut state = rt.state.lock().unwrap();
            state.mesh.force_up(peer_id, id);
            let link = state.links.insert(id);
            link.connection.generation = 1;
            link.connection.writer = Some(mpsc::channel(1).0);
            let (a, sent) = oneshot::channel();
            let (b, unsent) = oneshot::channel();
            link.connection.pending.insert((1, "sent".into()), a);
            link.connection.pending.insert((1, "unsent".into()), b);
            (sent, unsent)
        };
        let packet = |id: &str| super::json!({"type":"send","id":id}).into();
        let wake = rt.state.lock().unwrap().mesh.wake.clone();
        let writer = super::SocketWriter {
            traffic: &Default::default(),
            rt: &rt,
            peer_id,
            generation: 1,
            out: &out,
            wake: &wake,
            wire2: false,
        };
        assert!(super::queue_packet(&writer, id, packet("sent"))
            .await
            .is_ok());
        super::end_session(&rt, id, peer_id, "peer", 1);
        assert_eq!(sent.await.unwrap()["code"], "unknown");
        assert_eq!(unsent.await.unwrap()["code"], "unavailable");
        assert!(rx.try_recv().is_ok());
        assert!(super::queue_packet(&writer, id, packet("unsent"))
            .await
            .is_err());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn writer_burst_waits_for_capacity_without_losing_the_link() {
        use tokio::sync::mpsc;
        let rt = runtime();
        let peer_id = [4; 32];
        let id = LinkId::Mesh(peer_id);
        let (out, mut rx) = mpsc::channel(1);
        {
            let mut state = rt.state.lock().unwrap();
            state.mesh.force_up(peer_id, id);
            let link = state.links.insert(id);
            link.connection.generation = 1;
            link.connection.writer = Some(mpsc::channel(1).0);
        }
        let first = super::Message::Ping(vec![1].into());
        out.try_send(first.clone()).unwrap();
        let drain = tokio::spawn(async move {
            assert_eq!(rx.recv().await.unwrap(), first);
            rx.recv().await
        });
        let frame = super::json!({"type":"idle_cancel","subscription_id":"first"});
        let wake = rt.state.lock().unwrap().mesh.wake.clone();
        let writer = super::SocketWriter {
            traffic: &Default::default(),
            rt: &rt,
            peer_id,
            generation: 1,
            out: &out,
            wake: &wake,
            wire2: false,
        };
        assert!(super::queue_packet(&writer, id, frame.clone().into())
            .await
            .is_ok());
        let sent = tokio::time::timeout(Duration::from_secs(1), drain)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<super::Value>(sent.to_text().unwrap()).unwrap(),
            frame
        );
        assert!(rt.state.lock().unwrap().mesh.peer_up(&peer_id));
    }

    fn staged_control(rt: &Shared) -> super::Value {
        up(rt);
        let control = super::json!({"type":"idle_notice","id":"parked"});
        rt.state
            .lock()
            .unwrap()
            .links
            .try_get_mut(TEST_LINK)
            .unwrap()
            .control_outbox
            .push_back(control.clone());
        control
    }

    #[test]
    fn superseded_teardown_preserves_controls_when_winner_ends() {
        let rt = runtime();
        let control = staged_control(&rt);
        super::AFTER_CONTROL_HANDOFF.with(|hook| {
            hook.replace(Some(Box::new({
                let rt = rt.clone();
                move || super::end_session(&rt, TEST_LINK, TEST_PEER, "trusted", 1)
            })))
        });
        let (_, mut old_rx) = tokio::sync::mpsc::channel(1);
        teardown(&rt, TEST_LINK, TEST_PEER, "trusted", 0, &mut old_rx);
        let state = rt.state.lock().unwrap();
        let link = state
            .links
            .try_get(TEST_LINK)
            .expect("winner discarded a link with a parked control");
        assert_eq!(link.control_outbox.front(), Some(&control));
        assert!(!state.mesh.peer_up(&TEST_PEER));
    }

    #[tokio::test]
    async fn superseded_teardown_preserves_controls_during_winner_startup() {
        use std::{
            future::Future,
            task::{Context, Waker},
        };
        let (rt, local, temp) = root_runtime();
        let control = staged_control(&rt);
        let work = new_work(&rt);
        let (out, mut out_rx) = tokio::sync::mpsc::channel(1);
        out.try_send(super::Message::Ping(vec![].into())).unwrap();
        let admitted = super::super::handshake::Admitted {
            traffic: Default::default(),
            peer_spki: vec![],
            peer_name: "trusted".into(),
            kind: super::CredentialKind::First,
            credential_not_after: u64::MAX,
            direction: super::Direction::Inbound,
            renewal_only: false,
            presented: vec![],
            wire2: false,
            tls_kx: String::new(),
        };
        let (driver_tx, driver_rx) = tokio::sync::oneshot::channel();
        super::AFTER_CONTROL_HANDOFF.with(|hook| {
            hook.replace(Some(Box::new({
                let rt = rt.clone();
                move || {
                    let mut driver = Box::pin({
                        let rt = rt.clone();
                        async move {
                            super::drive_session(
                                rt,
                                TEST_LINK,
                                TEST_PEER,
                                "trusted".into(),
                                1,
                                local,
                                admitted,
                                false,
                                None,
                                None,
                                None,
                                &work,
                                &out,
                                super::pushes(),
                                futures_util::stream::pending(),
                            )
                            .await;
                        }
                    });
                    // A full wire queue pauses the winner in the startup drain.
                    assert!(driver
                        .as_mut()
                        .poll(&mut Context::from_waker(Waker::noop()))
                        .is_pending());
                    assert!(
                        rt.state
                            .lock()
                            .unwrap()
                            .links
                            .get(TEST_LINK)
                            .connection
                            .writer
                            .is_none(),
                        "winner left its startup drain before seeing the parked control"
                    );
                    assert!(driver_tx.send(tokio::spawn(driver)).is_ok());
                }
            })))
        });
        let (_, mut old_rx) = tokio::sync::mpsc::channel(1);
        teardown(&rt, TEST_LINK, TEST_PEER, "trusted", 0, &mut old_rx);
        let driver = driver_rx.await.unwrap();
        assert!(out_rx.try_recv().unwrap().is_ping());
        let frame = tokio::time::timeout(Duration::from_secs(1), out_rx.recv())
            .await
            .unwrap();
        assert_eq!(frame.unwrap(), text(control));
        driver.abort();
        assert!(driver.await.unwrap_err().is_cancelled());
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn superseded_teardown_reparks_the_unsent_suffix_in_order() {
        use super::json;
        let rt = runtime();
        let parked = staged_control(&rt);
        let (new_tx, mut new_rx) = tokio::sync::mpsc::channel(1);
        rt.state
            .lock()
            .unwrap()
            .links
            .try_get_mut(TEST_LINK)
            .unwrap()
            .connection
            .writer = Some(new_tx);
        let (old_tx, mut old_rx) = tokio::sync::mpsc::channel(1);
        let first = json!({"type":"idle_cancel","id":"first"});
        let second = json!({"type":"idle_cancel","id":"second"});
        assert!(old_tx.try_send(second.clone().into()).is_ok());
        super::teardown_with_packet(
            &rt,
            TEST_LINK,
            TEST_PEER,
            "trusted",
            0,
            &mut old_rx,
            Some(first.clone().into()),
        );
        assert_eq!(new_rx.try_recv().unwrap().value, first);
        assert!(new_rx.try_recv().is_err());
        let state = rt.state.lock().unwrap();
        assert_eq!(state.links.get(TEST_LINK).control_outbox, [second, parked]);
    }

    /// Report `status` for `message` to the test device.
    async fn owe(rt: &Shared, message: &str, status: &str) {
        super::engine::send_receipt(rt, TEST_LINK, message, "pi/target", status).await;
    }

    /// The receipts a connection of the test device writes, as (message,
    /// status), up to the one for the message `last`.
    async fn written_receipts(
        out: &mut tokio::sync::mpsc::Receiver<super::Message>,
        last: &str,
    ) -> Vec<(String, String)> {
        let mut written = Vec::new();
        loop {
            let receipt = socket_text_until(out, |frame| frame["type"] == "receipt").await;
            let field = |name: &str| receipt[name].as_str().unwrap().to_string();
            written.push((field("message_id"), field("status")));
            if receipt["message_id"] == last {
                return written;
            }
        }
    }

    /// The receipts a new connection of the test device has been written by
    /// the time it answers a request made on it.
    async fn receipts_written_at_start(
        rt: &Shared,
        local: Arc<super::LocalIdentity>,
    ) -> Vec<super::Value> {
        use futures_util::StreamExt;
        let request = text(super::json!({"type":"status","id":"asked"}));
        let stream =
            futures_util::stream::iter([Ok(request)]).chain(futures_util::stream::pending());
        let (task, mut out) = drive_test_socket(rt, local, new_work(rt), stream);
        let mut receipts = Vec::new();
        loop {
            let frame = socket_text_until(&mut out, |_| true).await;
            if frame["id"] == "asked" {
                break;
            }
            if frame["type"] == "receipt" {
                receipts.push(frame);
            }
        }
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        receipts
    }

    #[tokio::test]
    async fn one_receipt_waits_per_message_and_a_full_store_gives_up_one_that_is_not_final() {
        let (rt, local, temp) = root_runtime();
        up(&rt);
        // The device has no connection. Its message "twice" is delivered and
        // then read. A late repeat of the earlier status changes nothing,
        // and neither does another final status: the first one stands.
        for status in ["delivered", "read", "delivered", "dropped"] {
            owe(&rt, "twice", status).await;
        }
        owe(&rt, "not-final", "delivered").await;
        let finals: Vec<String> = (2..crate::intercom::link::RECEIPTS_HELD)
            .map(|n| format!("final-{n}"))
            .collect();
        for message in &finals {
            owe(&rt, message, "read").await;
        }
        // As many wait as may. The next takes the place of the one whose
        // message will be reported again.
        owe(&rt, "last", "read").await;
        let (task, mut out) =
            drive_test_socket(&rt, local, new_work(&rt), futures_util::stream::pending());
        let written = written_receipts(&mut out, "last").await;
        let messages: Vec<&str> = written
            .iter()
            .map(|(message, _)| message.as_str())
            .collect();
        let expected: Vec<&str> = ["twice"]
            .into_iter()
            .chain(finals.iter().map(String::as_str))
            .chain(["last"])
            .collect();
        assert_eq!(messages, expected);
        assert!(
            written.iter().all(|(_, status)| status == "read"),
            "{written:?}"
        );
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn a_receipt_from_another_session_waits_beside_the_one_from_the_target() {
        let (rt, local, temp) = root_runtime();
        up(&rt);
        owe(&rt, "reported-twice", "delivered").await;
        // Another session reports on the same message. The sender takes a
        // receipt only from the target, and still has to get that one.
        super::engine::send_receipt(&rt, TEST_LINK, "reported-twice", "pi/other", "read").await;
        let (task, mut out) =
            drive_test_socket(&rt, local, new_work(&rt), futures_util::stream::pending());
        let mut written = Vec::new();
        for _ in 0..2 {
            let receipt = socket_text_until(&mut out, |frame| frame["type"] == "receipt").await;
            written.push(format!(
                "{} {}",
                receipt["from"].as_str().unwrap(),
                receipt["status"].as_str().unwrap()
            ));
        }
        assert_eq!(written, ["pi/target delivered", "pi/other read"]);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_receipt_and_an_idle_notice_outlast_a_connection_that_takes_no_more() {
        let (rt, local, temp) = root_runtime();
        let notice = staged_control(&rt);
        // The connection in use takes one more frame and then no other:
        // nothing reads its inbox.
        let (stuck, mut unread) = tokio::sync::mpsc::channel(1);
        rt.state
            .lock()
            .unwrap()
            .links
            .get_mut(TEST_LINK)
            .connection
            .writer = Some(stuck);
        for message in ["first", "second"] {
            // Whoever reports a status stops waiting for the link in the end.
            let _ = tokio::time::timeout(Duration::from_secs(6), owe(&rt, message, "read")).await;
        }
        // That connection ends, and the device connects again. The receipt
        // the first connection took and never wrote is written as well.
        teardown(&rt, TEST_LINK, TEST_PEER, "trusted", 1, &mut unread);
        up_as(&rt, 2);
        let (task, mut out) = drive_test_generation(
            &rt,
            local,
            new_work(&rt),
            2,
            futures_util::stream::pending(),
        );
        let parked = socket_text_until(&mut out, |frame| frame["type"] == "idle_notice").await;
        assert_eq!(parked, notice);
        let written = written_receipts(&mut out, "second").await;
        let read = |message: &str| (message.to_string(), "read".to_string());
        assert_eq!(written, [read("first"), read("second")]);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        std::fs::remove_dir_all(temp).unwrap();
    }

    /// The test device's link, with its connection `generation` in use.
    fn up_as(rt: &Shared, generation: u64) {
        up(rt);
        let mut state = rt.state.lock().unwrap();
        state.links.get_mut(TEST_LINK).connection.generation = generation;
        state.mesh.arbitration.insert(
            TEST_PEER,
            super::Arbitration {
                generation,
                direction: super::Direction::Inbound,
                started_ms: 0,
                id: TEST_LINK,
            },
        );
    }

    /// A link takes a receipt from the step that shows it, before its
    /// session has started. The session writes it, once. When the session
    /// never starts, the receipt is still owed, and the device's next
    /// connection writes it.
    #[tokio::test]
    async fn a_receipt_taken_before_the_session_starts_is_written_once_also_when_that_session_never_starts(
    ) {
        let (rt, local, temp) = root_runtime();
        // A link as `admit` shows it: the writer is in place, and what is
        // pushed to it waits for the session.
        let shown = |generation: u64| {
            up_as(&rt, generation);
            let pushes = super::pushes();
            rt.state
                .lock()
                .unwrap()
                .links
                .get_mut(TEST_LINK)
                .connection
                .writer = Some(pushes.0.clone());
            pushes
        };
        let unread = shown(1);
        owe(&rt, "never-started", "read").await;
        assert!(
            !rt.state.lock().unwrap().receipt_waits(TEST_LINK),
            "the link that shows did not take the receipt"
        );
        // The dialer is stopped here: the connection goes with its session.
        let end = super::SessionEnd {
            rt: rt.clone(),
            id: TEST_LINK,
            peer_id: TEST_PEER,
            fp: "trusted".into(),
            generation: 1,
            ended: false,
        };
        drop(unread);
        drop(end);

        let pushes = shown(2);
        owe(&rt, "before-the-session", "read").await;
        let (task, mut out) = drive_test_pushes(
            &rt,
            local,
            new_work(&rt),
            2,
            pushes,
            futures_util::stream::pending(),
        );
        let mut written = written_receipts(&mut out, "before-the-session").await;
        owe(&rt, "last", "read").await;
        written.extend(written_receipts(&mut out, "last").await);
        let messages: Vec<&str> = written
            .iter()
            .map(|(message, _)| message.as_str())
            .collect();
        assert_eq!(messages, ["never-started", "before-the-session", "last"]);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        std::fs::remove_dir_all(temp).unwrap();
    }

    /// What the test holds of a connection of the test device whose peer
    /// it plays, on a clock that only the test moves.
    struct Played {
        clock: crate::clock::Clock,
        peer: tokio::sync::mpsc::Sender<
            Result<super::Message, tokio_tungstenite::tungstenite::Error>,
        >,
        out: tokio::sync::mpsc::Receiver<super::Message>,
        driver: tokio::task::JoinHandle<()>,
    }

    impl Played {
        /// Connection 1 of the device, started and waiting for its timers.
        async fn start(rt: &mut Shared, local: Arc<super::LocalIdentity>) -> Self {
            let clock = crate::clock::Clock::manual_for_test();
            clock.resume_at(1_000_000);
            Arc::get_mut(rt).unwrap().clock = clock.clone();
            up(rt);
            let (peer, from_peer) = tokio::sync::mpsc::channel(8);
            let incoming = Box::pin(futures_util::stream::unfold(
                from_peer,
                |mut rx| async move { rx.recv().await.map(|item| (item, rx)) },
            ));
            let (driver, out) = drive_test_socket(rt, local, new_work(rt), incoming);
            let ping = super::PING_INTERVAL.as_millis() as u64;
            armed(
                &clock,
                &[
                    ("intercom-mesh-ping", ping),
                    ("intercom-mesh-snapshot", 250),
                ],
            )
            .await;
            Self {
                clock,
                peer,
                out,
                driver,
            }
        }

        /// The connection sends its first ping, and the test has read it.
        async fn pinged(&mut self) -> Vec<u8> {
            let ping = super::PING_INTERVAL.as_millis() as u64;
            self.clock.manual().unwrap().advance(ping - 250);
            armed(
                &self.clock,
                &[("intercom-mesh-ping", 250), ("intercom-mesh-snapshot", 250)],
            )
            .await;
            self.clock.manual().unwrap().advance(250);
            let sent = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let Some(super::Message::Ping(payload)) = self.out.recv().await {
                        break payload.to_vec();
                    }
                }
            });
            sent.await.expect("the connection sent no ping")
        }

        /// The peer answers `ping`. The connection has taken the answer by
        /// the time it answers a ping of the peer's that follows.
        async fn answered(&mut self, ping: Vec<u8>) {
            use super::Message;
            self.peer
                .send(Ok(Message::Pong(ping.into())))
                .await
                .unwrap();
            self.peer
                .send(Ok(Message::Ping(b"then".to_vec().into())))
                .await
                .unwrap();
            let taken = tokio::time::timeout(Duration::from_secs(2), async {
                while !matches!(self.out.recv().await, Some(Message::Pong(payload)) if payload.as_ref() == b"then")
                {
                }
            });
            taken.await.expect("the connection answered no ping");
        }

        /// The connection ends and the device connects again. Returns the
        /// receipts its next connection writes, up to the one for `last`.
        async fn reconnected(
            self,
            rt: &Shared,
            local: Arc<super::LocalIdentity>,
            last: &str,
        ) -> Vec<(String, String)> {
            drop(self.peer);
            self.driver.await.unwrap();
            up_as(rt, 2);
            let (task, mut out) =
                drive_test_generation(rt, local, new_work(rt), 2, futures_util::stream::pending());
            let written = written_receipts(&mut out, last).await;
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            written
        }
    }

    // Regression: a ping confirmed only the first delivery. Replacing the
    // second delivery in place used to put its read ahead of the first.
    #[tokio::test]
    async fn read_receipts_replay_in_order_across_a_ping_between_deliveries() {
        let (mut rt, local, temp) = root_runtime();
        let mut link = Played::start(&mut rt, local.clone()).await;
        owe(&rt, "one", "delivered").await;
        assert_eq!(written_receipts(&mut link.out, "one").await.len(), 1);
        let ping = link.pinged().await;
        link.answered(ping).await;
        owe(&rt, "two", "delivered").await;
        assert_eq!(written_receipts(&mut link.out, "two").await.len(), 1);
        drop(link.peer);
        link.driver.await.unwrap();

        for message in ["one", "two", "last"] {
            owe(&rt, message, "read").await;
        }
        up_as(&rt, 2);
        let (task, mut out) = drive_test_generation(
            &rt,
            local,
            new_work(&rt),
            2,
            futures_util::stream::pending(),
        );
        let written = written_receipts(&mut out, "last").await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        std::fs::remove_dir_all(temp).unwrap();
        assert_eq!(
            written,
            ["one", "two", "last"].map(|id| (id.to_string(), "read".to_string()))
        );
    }

    #[tokio::test]
    async fn a_receipt_is_written_again_unless_its_connection_answered_a_ping_after_it() {
        let (mut rt, local, temp) = root_runtime();
        let mut first = Played::start(&mut rt, local.clone()).await;
        owe(&rt, "answered", "read").await;
        assert_eq!(written_receipts(&mut first.out, "answered").await.len(), 1);
        // The peer answers a ping that came after the receipt: it has read
        // the receipt. Another receipt is written after the answer.
        let ping = first.pinged().await;
        first.answered(ping).await;
        owe(&rt, "not-answered", "read").await;
        assert_eq!(
            written_receipts(&mut first.out, "not-answered").await.len(),
            1
        );
        let written = first.reconnected(&rt, local, "not-answered").await;
        assert_eq!(written, [("not-answered".to_string(), "read".to_string())]);
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn a_receipt_written_after_a_ping_went_out_is_not_done_with_when_that_ping_is_answered() {
        let (mut rt, local, temp) = root_runtime();
        let mut first = Played::start(&mut rt, local.clone()).await;
        // The ping is on its way when the receipt is written behind it.
        // The answer to the ping says nothing about the receipt.
        let ping = first.pinged().await;
        owe(&rt, "behind-the-ping", "read").await;
        assert_eq!(
            written_receipts(&mut first.out, "behind-the-ping")
                .await
                .len(),
            1
        );
        first.answered(ping).await;
        let written = first.reconnected(&rt, local, "behind-the-ping").await;
        assert_eq!(
            written,
            [("behind-the-ping".to_string(), "read".to_string())]
        );
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn a_full_store_keeps_a_receipt_that_an_ended_connection_took_and_never_wrote() {
        let (rt, local, temp) = root_runtime();
        up(&rt);
        // The connection in use takes one frame into its inbox and writes
        // nothing: nothing reads the inbox.
        let (stuck, mut unread) = tokio::sync::mpsc::channel(1);
        rt.state
            .lock()
            .unwrap()
            .links
            .get_mut(TEST_LINK)
            .connection
            .writer = Some(stuck);
        owe(&rt, "taken", "read").await;
        owe(&rt, "not-final", "delivered").await;
        let finals: Vec<String> = (2..crate::intercom::link::RECEIPTS_HELD)
            .map(|n| format!("final-{n}"))
            .collect();
        for message in &finals {
            owe(&rt, message, "read").await;
        }
        // That connection ends with as many waiting as may, and another
        // status is made. The receipt the connection took is still owed:
        // the one that gives way is the one whose message gets another.
        teardown(&rt, TEST_LINK, TEST_PEER, "trusted", 1, &mut unread);
        owe(&rt, "last", "read").await;
        up_as(&rt, 2);
        let (task, mut out) = drive_test_generation(
            &rt,
            local,
            new_work(&rt),
            2,
            futures_util::stream::pending(),
        );
        let written = written_receipts(&mut out, "last").await;
        let messages: Vec<&str> = written
            .iter()
            .map(|(message, _)| message.as_str())
            .collect();
        let expected: Vec<&str> = ["taken"]
            .into_iter()
            .chain(finals.iter().map(String::as_str))
            .chain(["last"])
            .collect();
        assert_eq!(messages, expected);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn a_full_store_of_final_receipts_gives_up_a_new_one_that_is_not_final() {
        use crate::intercom::link::{Receipts, RECEIPTS_HELD};
        let mut receipts = Receipts::default();
        let mut hold = |message: &str, status: &str| {
            let receipt = super::json!({"message_id":message,"from":"pi/target","status":status});
            let lost = receipts.hold(TEST_LINK, receipt, "root".into(), 0, None)?;
            Some(format!(
                "{} {}",
                lost["message_id"].as_str().unwrap(),
                lost["status"].as_str().unwrap()
            ))
        };
        for n in 0..RECEIPTS_HELD {
            assert_eq!(hold(&format!("final-{n}"), "read"), None);
        }
        // Another status follows "delivered", and none follows "read".
        assert_eq!(hold("late", "delivered").as_deref(), Some("late delivered"));
        // One that is final still takes the place of the oldest.
        assert_eq!(hold("late", "read").as_deref(), Some("final-0 read"));
        let written: Vec<String> = std::iter::from_fn(|| receipts.take(TEST_LINK, "root", 1, None))
            .map(|receipt| receipt["message_id"].as_str().unwrap().to_string())
            .collect();
        let expected: Vec<String> = (1..RECEIPTS_HELD)
            .map(|n| format!("final-{n}"))
            .chain(["late".to_string()])
            .collect();
        assert_eq!(written, expected);
    }

    #[tokio::test]
    async fn a_repeated_status_below_delivered_is_passed_to_a_claude_session_once() {
        use super::json;
        let rt = runtime();
        // What this machine passes on to the Claude session that sent the
        // message is read from the link the fixture routes it to.
        let (told, mut heard) = tokio::sync::mpsc::channel(8);
        {
            let mut state = rt.state.lock().unwrap();
            state
                .admit("mid", "claude/origin", "pi/target", true, rt.clock.now_ms())
                .unwrap();
            let delivery = state.messages.get_mut("mid").unwrap();
            delivery.outbound_link = Some(TEST_LINK);
            delivery.reply_link = Some(TEST_LINK);
            state.links.insert(TEST_LINK).connection.writer = Some(told);
        }
        let receipt = |status: &str| json!({"message_id":"mid","from":"pi/target","status":status});
        // The receiving machine repeats what its peer did not confirm.
        for status in ["held", "held", "read", "read"] {
            super::handle_mesh_receipt(&rt, TEST_LINK, &receipt(status)).await;
        }
        let mut passed_on = Vec::new();
        while let Ok(frame) = heard.try_recv() {
            passed_on.push(frame.value["status"].as_str().unwrap().to_string());
        }
        assert_eq!(passed_on, ["held", "read"]);
    }

    // Regression: a receipt that missed the last inbox slot must not
    // overtake the one already in it when the session starts writing.
    #[tokio::test]
    async fn receipts_stay_in_order_when_the_inbox_fills() {
        let (rt, local, temp) = root_runtime();
        up(&rt);
        let pushes = tokio::sync::mpsc::channel(1);
        rt.state
            .lock()
            .unwrap()
            .links
            .get_mut(TEST_LINK)
            .connection
            .writer = Some(pushes.0.clone());
        owe(&rt, "first", "read").await;
        owe(&rt, "second", "read").await;
        let (task, mut out) = drive_test_pushes(
            &rt,
            local,
            new_work(&rt),
            1,
            pushes,
            futures_util::stream::pending(),
        );
        let written = written_receipts(&mut out, "second").await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        std::fs::remove_dir_all(temp).unwrap();
        assert_eq!(
            written,
            ["first", "second"].map(|id| (id.to_string(), "read".to_string()))
        );
    }

    #[tokio::test]
    async fn a_receipt_that_finds_the_inbox_full_is_written_by_the_connection_when_it_has_room() {
        let (rt, local, temp) = root_runtime();
        up(&rt);
        let filler = || super::json!({"type":"error"});
        let stream = fill_inbox_then_send(rt.clone(), filler());
        let (task, mut out) = drive_test_socket(&rt, local, new_work(&rt), stream);
        let writer = wait_for(|| {
            rt.state
                .lock()
                .unwrap()
                .links
                .get(TEST_LINK)
                .connection
                .writer
                .clone()
        })
        .await;
        // The socket is not read: the connection stops with frames left in
        // its inbox. Once that is full, a receipt has to wait.
        let mut made = 0;
        let waiting = loop {
            while writer.try_send(filler().into()).is_ok() {}
            made += 1;
            let message = format!("made-{made}");
            owe(&rt, &message, "read").await;
            if rt.state.lock().unwrap().receipt_waits(TEST_LINK) {
                break message;
            }
            tokio::task::yield_now().await;
        };
        let written = written_receipts(&mut out, &waiting).await;
        assert_eq!(written.len(), made, "{written:?}");
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn a_receipt_is_written_only_in_the_mesh_its_message_came_in() {
        let linked_in = |rt: &Shared, root: &str| {
            up(rt);
            rt.state
                .lock()
                .unwrap()
                .links
                .get_mut(TEST_LINK)
                .connection
                .mesh_root = root.into();
        };
        // The device is in another mesh when it connects again.
        let (rt, local, temp) = root_runtime();
        linked_in(&rt, "first-mesh");
        owe(&rt, "in-the-first", "read").await;
        linked_in(&rt, "second-mesh");
        let written = receipts_written_at_start(&rt, local).await;
        assert!(
            written.is_empty(),
            "a receipt went to a device of another mesh: {written:?}"
        );
        std::fs::remove_dir_all(temp).unwrap();
        // This machine left its mesh meanwhile, and is in it again.
        let (rt, local, temp) = root_runtime();
        linked_in(&rt, "first-mesh");
        owe(&rt, "before-leaving", "read").await;
        super::set_inactive(&rt, "no mesh identity");
        linked_in(&rt, "first-mesh");
        let written = receipts_written_at_start(&rt, local).await;
        assert!(
            written.is_empty(),
            "a receipt outlasted the mesh it was held in: {written:?}"
        );
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn a_message_id_longer_than_a_receipt_may_carry_is_refused_for_a_webhook_too() {
        let mut rt = runtime();
        Arc::get_mut(&mut rt)
            .unwrap()
            .cfg
            .endpoints
            .push(crate::intercom::config::Endpoint {
                name: "hook".into(),
                url: "http://127.0.0.1:1".into(),
                secret: "secret".into(),
                auth: "hmac".into(),
                relay_plaintext: false,
            });
        up(&rt);
        rt.state
            .lock()
            .unwrap()
            .links
            .get_mut(TEST_LINK)
            .connection
            .writer = Some(tokio::sync::mpsc::channel(1).0);
        let send = super::json!({"type":"send","id":"long","message_id":"m".repeat(129),"to":"webhook/hook","body":"body"});
        let response = super::handle_mesh_send(
            &rt,
            TEST_LINK,
            1,
            &send,
            &new_work(&rt).deliveries,
            &mut None,
        )
        .await;
        assert_eq!(response["code"], "protocol", "{response}");
    }

    #[test]
    fn teardown_after_link_removed_does_not_deadlock() {
        let rt = runtime();
        let id = LinkId::Mesh([0x11; 32]);
        let peer_id = [0x11; 32];
        rt.state.lock().unwrap().links.insert(id);
        rt.state.lock().unwrap().links.remove(id);
        let (_tx, mut rx) = tokio::sync::mpsc::channel(4);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            teardown(&rt, id, peer_id, "deadlock-fp", 1, &mut rx);
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("teardown deadlocked after the link was already removed");
    }

    #[tokio::test]
    async fn rtt_probe_ping_pong_updates_peer_rtt_ms() {
        let (rt, local, temp) = root_runtime();
        up(&rt);
        rt.state.lock().unwrap().mesh.peers.push(super::PeerLive {
            fingerprint: "trusted".into(),
            state: "connected-inbound".into(),
            ..super::PeerLive::default()
        });
        let work = new_work(&rt);
        let (in_tx, in_rx) = tokio::sync::mpsc::channel(8);
        let incoming = Box::pin(futures_util::stream::unfold(in_rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        }));
        let (driver, mut outgoing) = drive_test_socket(&rt, local, work, incoming);
        // Drain initial snapshot frame.
        let _ = socket_text_until(&mut outgoing, |v| v["type"] == "snapshot").await;
        // Wait (bounded) for the 500ms initial RTT probe Ping on real time.
        let ping_payload = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match outgoing.recv().await.expect("socket closed before ping") {
                    super::Message::Ping(payload) => return payload,
                    _ => continue,
                }
            }
        })
        .await
        .expect("timed out waiting for RTT probe Ping");
        assert_eq!(ping_payload.len(), 8);
        let hold_start = std::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let min_rtt_ms = hold_start.elapsed().as_millis() as u64;
        in_tx
            .send(Ok(super::Message::Pong(ping_payload)))
            .await
            .unwrap();
        // Poll (bounded) until drive_session processes the Pong and records PeerLive.rtt_ms.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let rtt = loop {
            if let Some(rtt) = rt.state.lock().unwrap().mesh.peers[0].rtt_ms {
                break rtt;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for PeerLive.rtt_ms to be populated after Pong"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        assert!(
            rtt >= min_rtt_ms.saturating_sub(2) && (15..2_000).contains(&rtt),
            "unexpected real-clock RTT {rtt}ms (held {min_rtt_ms}ms)"
        );
        driver.abort();
        let _ = driver.await;
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[tokio::test]
    async fn heartbeat_pong_requires_matching_seq_and_records_exact_rtt() {
        let (mut rt, local, temp) = root_runtime();
        let clock = crate::clock::Clock::manual_for_test();
        let start_ms = 1_000_000;
        clock.resume_at(start_ms);
        Arc::get_mut(&mut rt).unwrap().clock = clock.clone();
        up(&rt);
        rt.state.lock().unwrap().mesh.peers.push(super::PeerLive {
            fingerprint: "trusted".into(),
            state: "connected-inbound".into(),
            ..super::PeerLive::default()
        });
        let work = new_work(&rt);
        let (in_tx, in_rx) = tokio::sync::mpsc::channel(8);
        let incoming = Box::pin(futures_util::stream::unfold(in_rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        }));
        let (driver, mut outgoing) = drive_test_socket(&rt, local, work, incoming);
        let _ = socket_text_until(&mut outgoing, |v| v["type"] == "snapshot").await;

        // Wait until drive_session registers its initial timers, then advance by PING_INTERVAL (20s).
        let manual = clock.manual().unwrap();
        let wait_timers = std::time::Instant::now() + Duration::from_secs(2);
        while !manual
            .status()
            .pending
            .iter()
            .any(|t| t.label == "intercom-mesh-ping")
        {
            assert!(
                std::time::Instant::now() < wait_timers,
                "timed out waiting for intercom-mesh-ping timer"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        // Advance 19_999ms first and wait for snapshot timer to settle with due_in_ms > 1
        // so advancing the final 1ms triggers the heartbeat Ping deterministically.
        manual.advance(super::PING_INTERVAL.as_millis() as u64 - 1);
        let wait_snap = std::time::Instant::now() + Duration::from_secs(2);
        while !manual
            .status()
            .pending
            .iter()
            .any(|t| t.label == "intercom-mesh-snapshot" && t.due_in_ms > 1)
        {
            assert!(
                std::time::Instant::now() < wait_snap,
                "timed out waiting for snapshot timer to re-arm: {:?}",
                manual.status().pending
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        manual.advance(1);
        let ping_payload = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match outgoing
                    .recv()
                    .await
                    .expect("socket closed before heartbeat ping")
                {
                    super::Message::Ping(payload) => return payload,
                    _ => continue,
                }
            }
        })
        .await
        .expect("timed out waiting for heartbeat Ping");
        assert_eq!(ping_payload.as_ref(), &1u64.to_be_bytes());

        // Mismatched Pong (seq=0) must NOT cancel the armed heartbeat timeout or set rtt_ms.
        in_tx
            .send(Ok(super::Message::Pong(0u64.to_be_bytes().to_vec().into())))
            .await
            .unwrap();
        // Send a Ping barrier and wait for its Pong echo so we know the mismatched Pong was processed.
        in_tx
            .send(Ok(super::Message::Ping(b"sync".to_vec().into())))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match outgoing
                    .recv()
                    .await
                    .expect("socket closed before sync pong")
                {
                    super::Message::Pong(p) if p.as_ref() == b"sync" => return,
                    _ => continue,
                }
            }
        })
        .await
        .expect("timed out waiting for sync Pong barrier");
        assert!(
            manual
                .status()
                .pending
                .iter()
                .any(|t| t.label == "intercom-mesh-pong"),
            "mismatched Pong must not disarm intercom-mesh-pong heartbeat timer"
        );
        assert_eq!(rt.state.lock().unwrap().mesh.peers[0].rtt_ms, None);

        // Advance manual clock by 37ms and reply with matching Pong (seq=1).
        manual.advance(37);
        in_tx
            .send(Ok(super::Message::Pong(ping_payload)))
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            if rt.state.lock().unwrap().mesh.peers[0].rtt_ms == Some(37)
                && !manual
                    .status()
                    .pending
                    .iter()
                    .any(|t| t.label == "intercom-mesh-pong")
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "expected exact Some(37) RTT and disarmed heartbeat timer; rtt={:?}, pending={:?}",
                rt.state.lock().unwrap().mesh.peers[0].rtt_ms,
                manual.status().pending
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(rt.network_status().await.peers[0].rtt_ms, Some(37));
        driver.abort();
        let _ = driver.await;
        std::fs::remove_dir_all(temp).unwrap();
    }

    /// Waits, without moving the clock, until every `(label, due_in_ms)`
    /// timer is pending: the session has caught up with the last step.
    async fn armed(clock: &crate::clock::Clock, timers: &[(&str, u64)]) {
        let manual = clock.manual().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let pending = manual.status().pending;
            if timers.iter().all(|(label, due)| {
                pending
                    .iter()
                    .any(|timer| timer.label == *label && timer.due_in_ms == *due)
            }) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timers {timers:?} never armed: {pending:?}"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// A snapshot is due every 250ms, so on a clock that moves in 250ms
    /// steps the ping and the pong deadline always come due together with
    /// one. Whichever the session takes first, the ping is sent and the
    /// silent link is closed in the step that reaches the deadline. The
    /// order is random, hence the rounds.
    #[tokio::test]
    async fn heartbeat_deadlines_due_together_with_a_snapshot_are_met_in_that_step() {
        let ping = super::PING_INTERVAL.as_millis() as u64;
        let pong = super::PONG_WAIT.as_millis() as u64;
        for round in 0..8 {
            let (mut rt, local, temp) = root_runtime();
            let clock = crate::clock::Clock::manual_for_test();
            clock.resume_at(1_000_000);
            Arc::get_mut(&mut rt).unwrap().clock = clock.clone();
            up(&rt);
            rt.state.lock().unwrap().mesh.peers.push(super::PeerLive {
                fingerprint: "trusted".into(),
                state: "connected-inbound".into(),
                ..super::PeerLive::default()
            });
            let work = new_work(&rt);
            // Held open and never written: a peer that answers nothing.
            let (_silent, in_rx) = tokio::sync::mpsc::channel(8);
            let incoming = Box::pin(futures_util::stream::unfold(in_rx, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            }));
            let (driver, mut outgoing) = drive_test_socket(&rt, local, work, incoming);
            let manual = clock.manual().unwrap();
            armed(
                &clock,
                &[
                    ("intercom-mesh-ping", ping),
                    ("intercom-mesh-snapshot", 250),
                ],
            )
            .await;
            manual.advance(ping - 250);
            armed(
                &clock,
                &[("intercom-mesh-ping", 250), ("intercom-mesh-snapshot", 250)],
            )
            .await;
            manual.advance(250);
            tokio::time::timeout(Duration::from_secs(2), async {
                while !matches!(outgoing.recv().await, Some(super::Message::Ping(_))) {}
            })
            .await
            .unwrap_or_else(|_| panic!("round {round}: no ping in the step it was due"));
            armed(
                &clock,
                &[
                    ("intercom-mesh-pong", pong),
                    ("intercom-mesh-snapshot", 250),
                ],
            )
            .await;
            manual.advance(pong - 250);
            armed(
                &clock,
                &[("intercom-mesh-pong", 250), ("intercom-mesh-snapshot", 250)],
            )
            .await;
            assert!(
                !driver.is_finished(),
                "round {round}: closed before the pong was overdue"
            );
            manual.advance(250);
            tokio::time::timeout(Duration::from_secs(2), driver)
                .await
                .unwrap_or_else(|_| {
                    panic!("round {round}: link open after the step its pong was due")
                })
                .unwrap();
            std::fs::remove_dir_all(temp).unwrap();
        }
    }

    #[tokio::test]
    async fn live_root_transfer_promotes_member_and_demotes_root() {
        let (mut rt_a, local_a, temp_a) = root_runtime();
        Arc::get_mut(&mut rt_a).unwrap().cfg.mesh = Some(crate::intercom::config::MeshConfig {
            listen: Some("127.0.0.1:0".into()),
            ..Default::default()
        });
        let peer_loaded = first_member(&rt_a, &temp_a);
        let dir_a = local_a.identity_dir().to_path_buf();
        let dir_b = peer_loaded.dir.clone();
        let fp_b = super::fingerprint(peer_loaded.device.spki());
        let peer_id_b = super::mesh_id(peer_loaded.device.spki());

        let sup_a = tokio::spawn({
            let rt = rt_a.clone();
            async move { super::supervise(rt).await }
        });
        let addr_a = bound_address(&rt_a).await;

        let mut rt_b = runtime();
        Arc::get_mut(&mut rt_b).unwrap().cfg.state_dir = temp_a.join("peer");
        Arc::get_mut(&mut rt_b).unwrap().cfg.mesh = Some(crate::intercom::config::MeshConfig {
            listen: Some("127.0.0.1:0".into()),
            peers: vec![crate::intercom::config::MeshPeer {
                address: addr_a,
                key: String::new(),
            }],
            ..Default::default()
        });
        let sup_b = tokio::spawn({
            let rt = rt_b.clone();
            async move { super::supervise(rt).await }
        });

        wait_for(|| {
            let state = rt_a.state.lock().unwrap();
            let link = state.links.try_get(super::LinkId::Mesh(peer_id_b))?;
            (state.mesh.peer_up(&peer_id_b)
                && state.mesh.admitted_members.contains(&peer_id_b)
                && link.connection.writer.is_some())
            .then_some(())
        })
        .await;

        // Rejected / invalid transfer leaves A as root untouched.
        let err = super::transfer_root(&rt_a, "nonexistent")
            .await
            .unwrap_err();
        assert!(err.contains("not connected"), "unexpected error: {err}");
        assert!(super::root_key_present(&dir_a));
        assert!(rt_a.state.lock().unwrap().mesh.is_root);

        // Live 2-phase transfer from A to B.
        let (target_name, target_fp) = super::transfer_root(&rt_a, "peer")
            .await
            .expect("live root transfer should succeed");
        assert_eq!(target_name, "peer");
        assert_eq!(target_fp, fp_b);

        // B is now root, A is now member.
        assert!(super::root_key_present(&dir_b));
        assert!(matches!(
            super::load_mesh(&dir_b),
            super::MeshIdentity::Ready(m) if m.root.is_some()
        ));
        assert!(rt_b.state.lock().unwrap().mesh.is_root);

        assert!(!super::root_key_present(&dir_a));
        assert!(matches!(
            super::load_mesh(&dir_a),
            super::MeshIdentity::Ready(m) if m.root.is_none()
        ));
        assert!(!rt_a.state.lock().unwrap().mesh.is_root);

        rt_a.stop.send(true).unwrap();
        rt_b.stop.send(true).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(2), sup_a).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), sup_b).await;
        std::fs::remove_dir_all(temp_a).unwrap();
    }

    #[tokio::test]
    async fn concurrent_live_root_transfers_leave_exactly_one_root() {
        let (mut rt_a, local_a, temp_a) = root_runtime();
        Arc::get_mut(&mut rt_a).unwrap().cfg.mesh = Some(crate::intercom::config::MeshConfig {
            listen: Some("127.0.0.1:0".into()),
            ..Default::default()
        });
        let base_b = temp_a.join("node-b");
        let base_c = temp_a.join("node-c");
        std::fs::create_dir_all(&base_b).unwrap();
        std::fs::create_dir_all(&base_c).unwrap();
        let peer_b = first_member(&rt_a, &base_b);
        let peer_c = first_member(&rt_a, &base_c);
        let dir_a = local_a.identity_dir().to_path_buf();
        let dir_b = peer_b.dir.clone();
        let dir_c = peer_c.dir.clone();
        let fp_b = super::fingerprint(peer_b.device.spki());
        let fp_c = super::fingerprint(peer_c.device.spki());
        let peer_id_b = super::mesh_id(peer_b.device.spki());
        let peer_id_c = super::mesh_id(peer_c.device.spki());

        let sup_a = tokio::spawn({
            let rt = rt_a.clone();
            async move { super::supervise(rt).await }
        });
        let addr_a = bound_address(&rt_a).await;

        let mut rt_b = runtime();
        Arc::get_mut(&mut rt_b).unwrap().cfg.state_dir = dir_b.parent().unwrap().to_path_buf();
        Arc::get_mut(&mut rt_b).unwrap().cfg.mesh = Some(crate::intercom::config::MeshConfig {
            listen: Some("127.0.0.1:0".into()),
            peers: vec![crate::intercom::config::MeshPeer {
                address: addr_a.clone(),
                key: String::new(),
            }],
            ..Default::default()
        });
        let sup_b = tokio::spawn({
            let rt = rt_b.clone();
            async move { super::supervise(rt).await }
        });

        let mut rt_c = runtime();
        Arc::get_mut(&mut rt_c).unwrap().cfg.state_dir = dir_c.parent().unwrap().to_path_buf();
        Arc::get_mut(&mut rt_c).unwrap().cfg.mesh = Some(crate::intercom::config::MeshConfig {
            listen: Some("127.0.0.1:0".into()),
            peers: vec![crate::intercom::config::MeshPeer {
                address: addr_a,
                key: String::new(),
            }],
            ..Default::default()
        });
        let sup_c = tokio::spawn({
            let rt = rt_c.clone();
            async move { super::supervise(rt).await }
        });

        wait_for(|| {
            let state = rt_a.state.lock().unwrap();
            let b_ok = state
                .links
                .try_get(super::LinkId::Mesh(peer_id_b))
                .is_some_and(|l| {
                    state.mesh.peer_up(&peer_id_b)
                        && state.mesh.admitted_members.contains(&peer_id_b)
                        && l.connection.writer.is_some()
                });
            let c_ok = state
                .links
                .try_get(super::LinkId::Mesh(peer_id_c))
                .is_some_and(|l| {
                    state.mesh.peer_up(&peer_id_c)
                        && state.mesh.admitted_members.contains(&peer_id_c)
                        && l.connection.writer.is_some()
                });
            (b_ok && c_ok).then_some(())
        })
        .await;

        let (res_b, res_c) = tokio::join!(
            super::transfer_root(&rt_a, &fp_b),
            super::transfer_root(&rt_a, &fp_c)
        );
        assert!(
            res_b.is_ok() ^ res_c.is_ok(),
            "res_b={res_b:?} res_c={res_c:?}"
        );

        let root_flags: Vec<bool> = [&dir_a, &dir_b, &dir_c]
            .into_iter()
            .map(|d| matches!(super::load_mesh(d), super::MeshIdentity::Ready(m) if m.root.is_some()))
            .collect();
        let root_count = root_flags.iter().filter(|&&r| r).count();
        assert_eq!(
            root_count, 1,
            "expected exactly 1 root on disk, got {root_flags:?}"
        );

        rt_a.stop.send(true).unwrap();
        rt_b.stop.send(true).unwrap();
        rt_c.stop.send(true).unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(2), sup_a).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), sup_b).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), sup_c).await;
        std::fs::remove_dir_all(temp_a).unwrap();
    }

    #[tokio::test]
    async fn live_root_transfer_rejects_wrong_ack_type_and_explicit_refusal() {
        let (rt_a, local_a, temp_a) = root_runtime();
        let dir_a = local_a.identity_dir().to_path_buf();
        let peer = first_member(&rt_a, &temp_a);
        super::RootAuthority::load(&dir_a)
            .unwrap()
            .admit_first(
                peer.presentation.as_bytes(),
                peer.device.spki(),
                rt_a.clock.now_ms(),
                super::DEFAULT_MEMBER_VALIDITY_MS,
            )
            .unwrap();
        let fp_peer = super::fingerprint(peer.device.spki());
        let peer_id = super::mesh_id(peer.device.spki());
        let link_id = super::LinkId::Mesh(peer_id);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<crate::intercom::Push>(8);
        {
            let mut state = rt_a.state.lock().unwrap();
            state.mesh.force_up(peer_id, link_id);
            state.mesh.is_root = true;
            state.mesh.admitted_members.insert(peer_id);
            state.mesh.peers.push(super::PeerLive {
                fingerprint: fp_peer.clone(),
                name: "peer".into(),
                state: "connected-inbound".into(),
                ..super::PeerLive::default()
            });
            let link = state.links.insert(link_id);
            link.connection.generation = 1;
            link.connection.peer_not_after = u64::MAX;
            link.mesh_raw_name = "peer".into();
            link.mesh_label = "peer".into();
            link.mesh_fingerprint = fp_peer.clone();
            link.connection.writer = Some(tx);
        }

        // Case 1: peer replies with wrong type (`other_ack`) + `v: 1` + `ok: true` -> must reject and keep root.
        let responder = tokio::spawn({
            let rt_a = rt_a.clone();
            async move {
                let push = rx.recv().await.expect("expected first root_transfer frame");
                let id = push.value["id"].clone();
                super::handle_rpc_reply(
                    &rt_a,
                    link_id,
                    1,
                    super::json!({
                        "type": "other_ack",
                        "v": 1,
                        "id": id,
                        "rpc_reply": true,
                        "ok": true,
                    }),
                );

                // Case 2: peer replies with `root_transfer_ack`, wrong `v: 2`, `ok: true` -> must reject and keep root.
                let push2 = rx
                    .recv()
                    .await
                    .expect("expected second root_transfer frame");
                let id2 = push2.value["id"].clone();
                super::handle_rpc_reply(
                    &rt_a,
                    link_id,
                    1,
                    super::json!({
                        "type": "root_transfer_ack",
                        "v": 2,
                        "id": id2,
                        "rpc_reply": true,
                        "ok": true,
                    }),
                );

                // Case 3: peer replies with `root_transfer_ack`, `v: 1`, `ok: false` -> must reject and keep root.
                let push3 = rx.recv().await.expect("expected third root_transfer frame");
                let id3 = push3.value["id"].clone();
                super::handle_rpc_reply(
                    &rt_a,
                    link_id,
                    1,
                    super::json!({
                        "type": "root_transfer_ack",
                        "v": 1,
                        "id": id3,
                        "rpc_reply": true,
                        "ok": false,
                        "error": "refused",
                    }),
                );
            }
        });

        let err1 = super::transfer_root(&rt_a, &fp_peer).await.unwrap_err();
        assert!(!err1.is_empty());
        assert!(super::root_key_present(&dir_a));
        assert!(rt_a.state.lock().unwrap().mesh.is_root);

        let err2 = super::transfer_root(&rt_a, &fp_peer).await.unwrap_err();
        assert!(!err2.is_empty());
        assert!(super::root_key_present(&dir_a));
        assert!(rt_a.state.lock().unwrap().mesh.is_root);

        let err3 = super::transfer_root(&rt_a, &fp_peer).await.unwrap_err();
        assert_eq!(err3, "refused");
        assert!(super::root_key_present(&dir_a));
        assert!(rt_a.state.lock().unwrap().mesh.is_root);
        assert!(matches!(
            super::load_mesh(&dir_a),
            super::MeshIdentity::Ready(m) if m.root.is_some()
        ));

        responder.await.unwrap();
        std::fs::remove_dir_all(temp_a).unwrap();
    }

    #[tokio::test]
    async fn live_root_transfer_refuses_revoked_target_before_sending_frame() {
        let (rt_a, local_a, temp_a) = root_runtime();
        let dir_a = local_a.identity_dir().to_path_buf();
        let peer = first_member(&rt_a, &temp_a);
        super::RootAuthority::load(&dir_a)
            .unwrap()
            .admit_first(
                peer.presentation.as_bytes(),
                peer.device.spki(),
                rt_a.clock.now_ms(),
                super::DEFAULT_MEMBER_VALIDITY_MS,
            )
            .unwrap();
        let fp_peer = super::fingerprint(peer.device.spki());
        let peer_id = super::mesh_id(peer.device.spki());
        let link_id = super::LinkId::Mesh(peer_id);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<crate::intercom::Push>(8);
        {
            let mut state = rt_a.state.lock().unwrap();
            state.mesh.force_up(peer_id, link_id);
            state.mesh.is_root = true;
            state.mesh.admitted_members.insert(peer_id);
            state.mesh.peers.push(super::PeerLive {
                fingerprint: fp_peer.clone(),
                name: "peer".into(),
                state: "connected-inbound".into(),
                ..super::PeerLive::default()
            });
            let link = state.links.insert(link_id);
            link.connection.generation = 1;
            link.connection.peer_not_after = u64::MAX;
            link.mesh_raw_name = "peer".into();
            link.mesh_label = "peer".into();
            link.mesh_fingerprint = fp_peer.clone();
            link.connection.writer = Some(tx);
        }

        // Revoke the member on disk while the stale link/admitted_members entry is still present.
        super::RootAuthority::load(&dir_a)
            .unwrap()
            .revoke(peer.device.spki())
            .unwrap();

        let err = super::transfer_root(&rt_a, &fp_peer).await.unwrap_err();
        assert!(
            err.contains("no longer an authorized mesh member"),
            "unexpected error: {err}"
        );
        assert!(
            matches!(
                rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ),
            "root_transfer frame must not be sent to a revoked target"
        );
        assert!(super::root_key_present(&dir_a));
        assert!(rt_a.state.lock().unwrap().mesh.is_root);
        assert!(matches!(
            super::load_mesh(&dir_a),
            super::MeshIdentity::Ready(m) if m.root.is_some()
        ));

        std::fs::remove_dir_all(temp_a).unwrap();
    }

    /// A session that is dropped ends its link also when another thread has
    /// panicked with the state locked: that thread is the one to fail, not
    /// the task that is dropped.
    #[test]
    fn a_dropped_session_ends_its_link_after_another_thread_panicked_with_the_state_locked() {
        let rt = runtime();
        up(&rt);
        let panicking = std::thread::spawn({
            let rt = rt.clone();
            move || {
                let _state = rt.state.lock().unwrap();
                panic!("this thread fails with the state locked");
            }
        });
        assert!(panicking.join().is_err() && rt.state.is_poisoned());
        drop(super::SessionEnd {
            rt: rt.clone(),
            id: TEST_LINK,
            peer_id: TEST_PEER,
            fp: "trusted".into(),
            generation: 1,
            ended: false,
        });
        let state = rt
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(!state.mesh.peer_up(&TEST_PEER), "the link is still listed");
    }

    // What a dialer leaves behind when the mesh loop stops it.

    /// A root that listens and a member, each with the loop that runs its
    /// mesh. The member dials `peers`, where `ROOT` stands for the root, and
    /// the address it dials the root at is returned: the root's port under
    /// a name, which is not what the root reports of itself.
    async fn supervised_pair(
        peers: &[&str],
    ) -> (
        Shared,
        Shared,
        String,
        std::path::PathBuf,
        [tokio::task::JoinHandle<()>; 2],
    ) {
        let (mut root_rt, _, temp) = root_runtime();
        Arc::get_mut(&mut root_rt).unwrap().cfg.mesh = Some(crate::intercom::config::MeshConfig {
            listen: Some("127.0.0.1:0".into()),
            ..Default::default()
        });
        first_member(&root_rt, &temp);
        let mut peer_rt = runtime();
        let peer_cfg = &mut Arc::get_mut(&mut peer_rt).unwrap().cfg;
        peer_cfg.state_dir = temp.join("peer");
        peer_cfg.mesh = Some(crate::intercom::config::MeshConfig {
            listen: Some(String::new()),
            ..Default::default()
        });
        let root_task = tokio::spawn(super::supervise(root_rt.clone()));
        let bound: std::net::SocketAddr = bound_address(&root_rt).await.parse().unwrap();
        let addr = format!("localhost:{}", bound.port());
        for peer in peers {
            let at = if *peer == "ROOT" { addr.as_str() } else { peer };
            super::super::peers::upsert_peer_addr(&peer_rt.cfg.state_dir, "", "", at, "lan", 1)
                .unwrap();
        }
        let peer_task = tokio::spawn(super::supervise(peer_rt.clone()));
        (root_rt, peer_rt, addr, temp, [root_task, peer_task])
    }

    /// Wait until the two are linked and the member's peer book holds all
    /// that their link puts there. That is the address the member dialled,
    /// which its dialer records when the session starts, and the root's port
    /// at the address the link goes to, which is what the root reports of
    /// itself. Each is written once, by a task of its own, in either order,
    /// and nothing more comes into the book.
    async fn linked(root_rt: &Shared, peer_rt: &Shared, dialled: &str) {
        for rt in [root_rt, peer_rt] {
            wait_for(|| (rt.state.lock().unwrap().mesh.mesh_links == 1).then_some(())).await;
        }
        let reported = bound_address(root_rt).await;
        let on_record = || {
            let book = super::super::peers::load_peers(&peer_rt.cfg.state_dir);
            let from_link = |addr: &str| {
                book.peers
                    .iter()
                    .flat_map(|peer| &peer.addresses)
                    .any(|at| at.addr == addr && at.source == "handshake")
            };
            (from_link(dialled) && from_link(&reported)).then_some(())
        };
        wait_for(on_record).await;
    }

    async fn stop_pair(
        rts: [&Shared; 2],
        tasks: [tokio::task::JoinHandle<()>; 2],
        temp: std::path::PathBuf,
    ) {
        for rt in rts {
            rt.stop.send(true).unwrap();
        }
        for task in tasks {
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .expect("the mesh loop did not stop")
                .unwrap();
        }
        std::fs::remove_dir_all(temp).unwrap();
    }

    /// The one link of `rt`, and a request written to its connection in use
    /// that waits for its reply.
    fn written_request(
        rt: &Shared,
    ) -> (
        [u8; 32],
        super::Arbitration,
        tokio::sync::oneshot::Receiver<super::Value>,
    ) {
        let mut state = rt.state.lock().unwrap();
        let (peer_id, row) = state
            .mesh
            .arbitration
            .iter()
            .next()
            .map(|(peer_id, row)| (*peer_id, row.clone()))
            .unwrap();
        let (reply, waiter) = tokio::sync::oneshot::channel();
        let connection = &mut state.links.get_mut(row.id).connection;
        connection
            .pending
            .insert((row.generation, "written".into()), reply);
        connection
            .written
            .insert((row.generation, "written".into()));
        (peer_id, row, waiter)
    }

    /// Take `addr` out of the peer book of `rt` and tell its mesh loop,
    /// which stops the dialer of that address.
    fn forget_address(rt: &Shared, addr: &str) {
        assert!(super::super::peers::remove_peer(&rt.cfg.state_dir, addr).unwrap());
        rt.state.lock().unwrap().mesh.peers_wake.notify_one();
    }

    /// The mesh loop stops the dialer of an address that has left the peer
    /// book. The link that dialer made ends with it: its connection is
    /// closed, so the machine may not go on listing the link as up, and a
    /// request written to it has no reply to wait for.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_link_ends_with_the_dialer_that_made_it() {
        let (root_rt, peer_rt, addr, temp, tasks) = supervised_pair(&["ROOT"]).await;
        linked(&root_rt, &peer_rt, &addr).await;
        let (_, _, mut waiter) = written_request(&peer_rt);

        forget_address(&peer_rt, &addr);
        let ended = || {
            let state = peer_rt.state.lock().unwrap();
            let mesh = &state.mesh;
            (mesh.arbitration.is_empty()
                && mesh.live_sockets == 0
                && mesh.mesh_links == 0
                && mesh.peers.is_empty())
            .then_some(())
        };
        if tokio::time::timeout(Duration::from_secs(2), wait_for(ended))
            .await
            .is_err()
        {
            let state = peer_rt.state.lock().unwrap();
            let rows: Vec<_> = state
                .mesh
                .peers
                .iter()
                .map(|row| format!("{} {}", row.address, row.state))
                .collect();
            panic!(
                "the link outlived its dialer: {} links, {} sockets, rows {rows:?}",
                state.mesh.arbitration.len(),
                state.mesh.live_sockets
            );
        }
        assert_eq!(
            waiter.try_recv().expect("the request was left waiting")["code"],
            "unknown"
        );
        stop_pair([&root_rt, &peer_rt], tasks, temp).await;
    }

    /// The same for a connection that a newer one of the device has
    /// replaced and that is still read: when its dialer is stopped, nothing
    /// reads it any more, and the connection in use stays as it is.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_replaced_connection_is_no_longer_read_once_its_dialer_is_stopped() {
        let (root_rt, peer_rt, addr, temp, tasks) = supervised_pair(&["ROOT"]).await;
        linked(&root_rt, &peer_rt, &addr).await;
        let (peer_id, dialled, mut waiter) = written_request(&peer_rt);
        // A newer connection of the root takes the link over, as one that
        // wins the tie-break does.
        let (in_use, _inlet) = tokio::sync::mpsc::channel(1);
        let newer = {
            let mut state = peer_rt.state.lock().unwrap();
            super::supersede(&mut state, dialled.id);
            let generation = state.mesh.allocate_generation();
            let direction = super::Direction::Inbound;
            state.mesh.arbitration.insert(
                peer_id,
                super::Arbitration {
                    generation,
                    direction,
                    ..dialled.clone()
                },
            );
            let connection = &mut state.links.get_mut(dialled.id).connection;
            connection.generation = generation;
            connection.writer = Some(in_use);
            state.mesh.live_sockets += 1;
            generation
        };
        let standing = || {
            let state = peer_rt.state.lock().unwrap();
            let connection = &state.links.get(dialled.id).connection;
            (
                connection.draining,
                state.mesh.arbitration[&peer_id].generation,
                state.mesh.live_sockets,
            )
        };
        assert_eq!(standing(), (Some(dialled.generation), newer, 1));

        forget_address(&peer_rt, &addr);
        let unread = || standing().0.is_none().then_some(());
        assert!(
            tokio::time::timeout(Duration::from_secs(2), wait_for(unread))
                .await
                .is_ok(),
            "the replaced connection is still listed as read, with its dialer stopped"
        );
        assert_eq!(
            standing(),
            (None, newer, 1),
            "the connection in use was touched"
        );
        assert_eq!(
            waiter.try_recv().expect("the request was left waiting")["code"],
            "unknown"
        );
        stop_pair([&root_rt, &peer_rt], tasks, temp).await;
    }

    /// A dial that is under way when its dialer is stopped leaves nothing
    /// behind when its address left the peer book. When the mesh went
    /// inactive, the row of the address may not go on saying `connecting`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_dial_under_way_leaves_no_row_that_says_connecting() {
        // An address that takes a connection and then says nothing.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at_silent = silent.local_addr().unwrap().to_string();
        let (taken, dials) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            silent
                .incoming()
                .flatten()
                .try_for_each(|dial| taken.send(dial))
        });
        let closed = |mut dial: std::net::TcpStream| {
            dial.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut hello = Vec::new();
            std::io::Read::read_to_end(&mut dial, &mut hello).is_ok()
        };
        let (root_rt, peer_rt, _, temp, tasks) = supervised_pair(&[&at_silent]).await;
        let rows = || -> Vec<String> {
            peer_rt
                .state
                .lock()
                .unwrap()
                .mesh
                .peers
                .iter()
                .map(|row| format!("{} {}", row.address, row.state))
                .collect()
        };
        let connecting = [format!("{at_silent} connecting")];

        let dial = dials
            .recv_timeout(Duration::from_secs(5))
            .expect("the address was never dialled");
        assert_eq!(rows(), connecting);
        forget_address(&peer_rt, &at_silent);
        wait_for(|| rows().is_empty().then_some(())).await;
        assert!(closed(dial), "the dial was left open");

        super::super::peers::upsert_peer_addr(&peer_rt.cfg.state_dir, "", "", &at_silent, "lan", 2)
            .unwrap();
        peer_rt.state.lock().unwrap().mesh.peers_wake.notify_one();
        let dial = dials
            .recv_timeout(Duration::from_secs(5))
            .expect("the address was never dialled again");
        assert_eq!(rows(), connecting);
        std::fs::remove_dir_all(peer_rt.cfg.state_dir.join("mesh")).unwrap();
        wait_for(|| (peer_rt.state.lock().unwrap().mesh.state == "inactive").then_some(())).await;
        assert!(closed(dial), "the dial was left open");
        assert_eq!(
            rows(),
            [format!("{at_silent} disconnected")],
            "nothing is dialled while the mesh is inactive"
        );
        stop_pair([&root_rt, &peer_rt], tasks, temp).await;
    }

    /// A socket that takes a frame at `rate` bytes a second.
    fn slow_sink(
        rate: u64,
        taken: tokio::sync::mpsc::UnboundedSender<usize>,
    ) -> std::pin::Pin<Box<dyn futures_util::Sink<super::Message, Error = std::convert::Infallible> + Send>> {
        Box::pin(futures_util::sink::unfold(taken, move |taken, message: super::Message| async move {
            let len = message.len();
            tokio::time::sleep(Duration::from_millis(len as u64 * 1000 / rate)).await;
            let _ = taken.send(len);
            Ok(taken)
        }))
    }

    #[tokio::test(start_paused = true)]
    async fn a_one_mebibyte_frame_survives_a_slow_link() {
        let (out, mut frames) = tokio::sync::mpsc::channel(4);
        let (taken, mut sent) = tokio::sync::mpsc::unbounded_channel();
        let writer = tokio::spawn(async move {
            super::write_frames(slow_sink(40 * 1024, taken), &mut frames, &Default::default(), false, |_| true).await
        });
        out.send(super::Message::Text("x".repeat(1 << 20).into())).await.unwrap();
        out.send(super::Message::Ping(vec![0; 8].into())).await.unwrap();
        assert_eq!(sent.recv().await, Some(1 << 20));
        assert_eq!(sent.recv().await, Some(8));
        drop(out);
        writer.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_dead_socket_still_ends_a_large_write() {
        let (out, mut frames) = tokio::sync::mpsc::channel(4);
        let (taken, _sent) = tokio::sync::mpsc::unbounded_channel();
        out.send(super::Message::Text("x".repeat(1 << 20).into())).await.unwrap();
        let started = tokio::time::Instant::now();
        super::write_frames(slow_sink(1, taken), &mut frames, &Default::default(), false, |_| true).await;
        assert!(started.elapsed() <= super::WRITE_TIMEOUT + Duration::from_secs(32));
    }

    /// A socket a test holds both ends of: what the session writes waits in a
    /// channel of one until the test reads it.
    struct Pipe {
        incoming: tokio::sync::mpsc::Receiver<super::Message>,
        outgoing: std::pin::Pin<Box<dyn futures_util::Sink<super::Message, Error = tokio_tungstenite::tungstenite::Error> + Send>>,
    }

    impl futures_util::Stream for Pipe {
        type Item = Result<super::Message, tokio_tungstenite::tungstenite::Error>;
        fn poll_next(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            self.incoming.poll_recv(cx).map(|frame| frame.map(Ok))
        }
    }

    impl futures_util::Sink<super::Message> for Pipe {
        type Error = tokio_tungstenite::tungstenite::Error;
        fn poll_ready(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<(), Self::Error>> {
            self.outgoing.as_mut().poll_ready(cx)
        }
        fn start_send(mut self: std::pin::Pin<&mut Self>, item: super::Message) -> Result<(), Self::Error> {
            self.outgoing.as_mut().start_send(item)
        }
        fn poll_flush(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<(), Self::Error>> {
            self.outgoing.as_mut().poll_flush(cx)
        }
        fn poll_close(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<(), Self::Error>> {
            self.outgoing.as_mut().poll_close(cx)
        }
    }

    /// A real session with its writer, on a v2 link: the ends a test holds.
    struct V2Session {
        rt: Shared,
        inbound: tokio::sync::mpsc::Sender<super::Message>,
        outbound: tokio::sync::mpsc::Receiver<super::Message>,
        task: tokio::task::JoinHandle<()>,
        temp: std::path::PathBuf,
    }

    async fn v2_session() -> V2Session {
        let (rt, local, temp) = device_runtime();
        let (inbound, incoming) = tokio::sync::mpsc::channel(64);
        let (taken, outbound) = tokio::sync::mpsc::channel(1);
        let pipe = Pipe {
            incoming,
            outgoing: Box::pin(futures_util::sink::unfold(
                taken,
                |taken: tokio::sync::mpsc::Sender<super::Message>, message| async move {
                    taken.send(message).await.map_err(|_| tokio_tungstenite::tungstenite::Error::ConnectionClosed)?;
                    Ok(taken)
                },
            )),
        };
        let admitted = super::super::handshake::Admitted {
            traffic: Default::default(),
            peer_spki: vec![],
            peer_name: "trusted".into(),
            kind: super::CredentialKind::First,
            credential_not_after: u64::MAX,
            direction: super::Direction::Inbound,
            renewal_only: false,
            presented: vec![],
            tls_kx: String::new(),
            wire2: true,
        };
        let task = tokio::spawn({
            let rt = rt.clone();
            let work = new_work(&rt);
            async move {
                super::session(rt, TEST_LINK, pipe, TEST_PEER, "fp".into(), 1, local, admitted,
                    false, None, None, None, &work, super::pushes(), None).await;
            }
        });
        wait_for(|| {
            rt.state.lock().unwrap().links.get(TEST_LINK).connection.writer.is_some().then_some(())
        })
        .await;
        V2Session { rt, inbound, outbound, task, temp }
    }

    impl V2Session {
        fn attempt(&self, size: usize) -> tokio::task::JoinHandle<crate::intercom::engine::DirectAttempt> {
            let rt = self.rt.clone();
            let request = super::json!({"type":"send","to":"pi/target","from_mode":"bypass",
                "message_id":"mid","body":"x".repeat(size)});
            tokio::spawn(async move {
                crate::intercom::engine::device_attempt(&rt, TEST_LINK, "authenticated-root", Some(1), request).await
            })
        }

        /// The next chunk the socket takes; other messages are passed by.
        async fn chunk(&mut self) -> usize {
            loop {
                let message = tokio::time::timeout(Duration::from_secs(20), self.outbound.recv())
                    .await
                    .expect("nothing written")
                    .expect("the socket closed");
                if message.len() > 8 * 1024 {
                    break message.len();
                }
            }
        }

        async fn cut(self) {
            drop(self.inbound);
            drop(self.outbound);
            tokio::time::timeout(Duration::from_secs(20), self.task).await.unwrap().unwrap();
            std::fs::remove_dir_all(self.temp).unwrap();
        }
    }

    /// Whether the attempt ended as one that may have arrived.
    fn outcome_unknown(attempt: crate::intercom::engine::DirectAttempt) -> bool {
        use crate::intercom::engine::DirectAttempt::*;
        match attempt {
            Reply(reply) => reply["code"] == "unknown",
            Failed { status, .. } => status == "unknown",
            NoWrite => false,
        }
    }

    /// A request queued behind another transfer has not been written: a cut
    /// there proves it, and it may go by relay.
    #[tokio::test]
    async fn a_cut_before_the_first_chunk_is_a_proven_no_write() {
        let mut v2 = v2_session().await;
        let first = v2.attempt(900 * 1024);
        v2.chunk().await;
        let second = v2.attempt(100);
        tokio::time::sleep(Duration::from_millis(100)).await;
        v2.cut().await;
        use crate::intercom::engine::DirectAttempt;
        assert!(matches!(second.await.unwrap(), DirectAttempt::NoWrite));
        assert!(outcome_unknown(first.await.unwrap()));
    }

    #[tokio::test]
    async fn a_cut_between_chunks_leaves_the_outcome_unknown() {
        let mut v2 = v2_session().await;
        let attempt = v2.attempt(900 * 1024);
        v2.chunk().await;
        v2.chunk().await;
        v2.cut().await;
        assert!(outcome_unknown(attempt.await.unwrap()));
    }

    /// The transfer a replaced connection had started goes on to its end, and
    /// what it had not started is answered as not written.
    #[tokio::test]
    async fn a_replaced_connection_finishes_its_transfer_and_starts_no_other() {
        let mut v2 = v2_session().await;
        let first = v2.attempt(900 * 1024);
        let mut taken = v2.chunk().await;
        let second = v2.attempt(100);
        tokio::time::sleep(Duration::from_millis(100)).await;
        {
            let mut state = v2.rt.state.lock().unwrap();
            super::supersede(&mut state, TEST_LINK);
            state.mesh.arbitration.get_mut(&TEST_PEER).unwrap().generation = 2;
            state.mesh.wake.notify_waiters();
        }
        use crate::intercom::engine::DirectAttempt;
        assert!(matches!(second.await.unwrap(), DirectAttempt::NoWrite));
        // Far longer than the grace period of a replaced connection. The
        // last chunk is a small one, which `chunk` passes by.
        while taken < 900 * 1024 - crate::wire::CHUNK {
            v2.rt.clock.manual().unwrap().advance(300);
            tokio::time::sleep(Duration::from_millis(20)).await;
            taken += v2.chunk().await;
        }
        assert!(!first.is_finished(), "its answer is still awaited");
        v2.cut().await;
        assert!(outcome_unknown(first.await.unwrap()));
    }

    /// A stall at the start, amid or before the end of a transfer lasts as
    /// long as a 900 KiB frame of version 1 was given, and cuts nothing.
    #[tokio::test(start_paused = true)]
    async fn a_chunk_may_stall_as_long_as_the_whole_frame_could() {
        use futures_util::Sink;
        let (out, mut queued) = tokio::sync::mpsc::channel(4);
        let (taken, mut socket) = tokio::sync::mpsc::channel::<super::Message>(1);
        let sink: std::pin::Pin<Box<dyn Sink<super::Message, Error = ()> + Send>> =
            Box::pin(futures_util::sink::unfold(
                taken,
                |taken: tokio::sync::mpsc::Sender<super::Message>, message| async move {
                    taken.send(message).await.map_err(drop)?;
                    Ok(taken)
                },
            ));
        let writer = tokio::spawn(async move {
            super::write_frames(sink, &mut queued, &Default::default(), true, |_| true).await;
        });
        let body = "x".repeat(900 * 1024);
        out.send(text(super::json!({"type":"send","id":"r","message_id":"m","to":"pi/a",
            "from_mode":"bypass","body":body})))
        .await
        .unwrap();
        let mut read = 0;
        for chunk in 0.. {
            if read >= body.len() {
                break;
            }
            if [0, 20, 55].contains(&chunk) {
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
            read += socket.recv().await.expect("the transfer was cut").len();
        }
        drop(out);
        writer.await.unwrap();
    }

    /// Marking it written would have the next pong count it as delivered.
    #[tokio::test]
    async fn a_receipt_with_no_v2_form_is_not_taken_for_delivered() {
        use super::json;
        let mut v2 = v2_session().await;
        {
            let mut state = v2.rt.state.lock().unwrap();
            let now = v2.rt.clock.now_ms();
            for (message, status) in [("odd", "no_such_status"), ("fine", "read")] {
                let frame = json!({"type":"receipt","message_id":message,"from":"pi/target",
                    "status":status});
                let root = "authenticated-root".to_string();
                state.mesh.receipts.hold(TEST_LINK, frame, root, now, Some(1));
            }
            state.mesh.wake.notify_waiters();
        }
        let payload = loop {
            v2.rt.clock.manual().unwrap().advance(100);
            let message = tokio::time::timeout(Duration::from_millis(100), v2.outbound.recv());
            if let Ok(Some(super::Message::Ping(payload))) = message.await {
                break payload;
            }
        };
        v2.inbound.send(super::Message::Pong(payload)).await.unwrap();
        wait_for(|| {
            let held = format!("{:?}", v2.rt.state.lock().unwrap().mesh.receipts);
            (!held.contains("fine")).then_some(())
        })
        .await;
        {
            let mut state = v2.rt.state.lock().unwrap();
            let held: Vec<serde_json::Value> = std::iter::from_fn(|| {
                let receipts = &mut state.mesh.receipts;
                receipts.take(TEST_LINK, "authenticated-root", 2, None)
            })
            .collect();
            assert_eq!(held.len(), 1, "{held:?}");
            assert_eq!(held[0]["message_id"], "odd");
        }
        v2.cut().await;
    }

    /// Half a transfer is not a message: it is not delivered, and the whole
    /// one sent on the next link is delivered once.
    #[tokio::test]
    async fn a_transfer_cut_on_its_way_in_is_delivered_once_when_sent_again() {
        use super::json;
        let (rt, local, temp) = device_runtime();
        let mut plugin = add_session(&rt, "pi/target");
        let now = rt.clock.now_ms();
        let send = json!({"type":"send","id":"one","message_id":"mid","to":"pi/target",
            "from_mode":"prompting","body":"x".repeat(900 * 1024),
            "created_at_ms":now,"expires_at_ms":now + 60_000});
        let pieces = crate::wire::split(
            crate::wire::encode(&crate::wire::direct::encode(&send).unwrap()).unwrap(),
        );
        let work = new_work(&rt);
        let mut delivered = 0;
        for (generation, count) in [(1, pieces.len() / 2), (2, pieces.len())] {
            device_up_as(&rt, generation);
            let (frames, incoming) = tokio::sync::mpsc::channel(128);
            for piece in &pieces[..count] {
                frames.try_send(super::Message::Binary(piece.clone().into())).unwrap();
            }
            let incoming = Box::pin(futures_util::stream::unfold(incoming, |mut rx| async move {
                rx.recv().await.map(|frame| (Ok(frame), rx))
            }));
            let (session, mut outgoing) =
                drive_test_wire2(&rt, local.clone(), work.clone(), generation, incoming);
            if count == pieces.len() {
                let ack = socket_text_until(&mut outgoing, |frame| frame["id"] == "one").await;
                assert_eq!(ack["status"], "accepted", "{ack}");
            }
            while let Ok(Some(push)) =
                tokio::time::timeout(Duration::from_millis(300), plugin.recv()).await
            {
                delivered += 1;
                if let Some(written) = push.written {
                    let _ = written.send(Ok(()));
                }
            }
            drop(frames);
            session.await.unwrap();
        }
        assert_eq!(delivered, 1);
        std::fs::remove_dir_all(temp).unwrap();
    }

    /// Two supervised devices with the member dialled through a weak link to
    /// the root; the session `pi/target` of the root counts what it is given.
    async fn weak_pair(
        delay: Duration,
        rate: usize,
    ) -> (Shared, Shared, Arc<std::sync::atomic::AtomicUsize>, std::path::PathBuf, [tokio::task::JoinHandle<()>; 2]) {
        let (root_rt, peer_rt, _, temp, tasks) = supervised_pair(&[]).await;
        let port = bound_address(&root_rt).await.parse::<std::net::SocketAddr>().unwrap().port();
        let weak = crate::intercom::weak_link::start(([127, 0, 0, 1], port).into(), delay, rate).await;
        let mut plugin = add_session(&root_rt, "pi/target");
        let delivered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = delivered.clone();
        tokio::spawn(async move {
            while let Some(push) = plugin.recv().await {
                if push.value.to_string().len() > 150 * 1024 {
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                if let Some(written) = push.written {
                    let _ = written.send(Ok(()));
                }
            }
        });
        super::super::peers::upsert_peer_addr(&peer_rt.cfg.state_dir, "", "", &weak.addr.to_string(), "lan", 1)
            .unwrap();
        peer_rt.state.lock().unwrap().mesh.peers_wake.notify_one();
        for rt in [&root_rt, &peer_rt] {
            wait_for(|| (rt.state.lock().unwrap().mesh.mesh_links == 1).then_some(())).await;
        }
        tokio::time::timeout(Duration::from_secs(20), async {
            while peer_rt.resolve_with_link("pi/target").await.is_err() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        (root_rt, peer_rt, delivered, temp, tasks)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_large_body_arrives_over_a_600_ms_round_trip() {
        let (root_rt, peer_rt, delivered, temp, tasks) =
            weak_pair(Duration::from_millis(300), 0).await;
        let result = peer_rt
            .send("", "pi/target", &"x".repeat(200 * 1024), "", "")
            .await
            .unwrap();
        assert_eq!(result["status"], "accepted", "{result}");
        wait_for(|| (delivered.load(std::sync::atomic::Ordering::SeqCst) == 1).then_some(())).await;
        stop_pair([&root_rt, &peer_rt], tasks, temp).await;
    }

    /// The link stays up through a transfer of some seconds, and the member
    /// still answers what the root asks meanwhile: its answer goes between
    /// the chunks.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_throttled_transfer_keeps_the_link_and_lets_answers_through() {
        let (root_rt, peer_rt, delivered, temp, tasks) =
            weak_pair(Duration::from_millis(50), 200 * 1024).await;
        let mut back = add_session(&peer_rt, "pi/back");
        tokio::spawn(async move {
            while let Some(push) = back.recv().await {
                if let Some(written) = push.written {
                    let _ = written.send(Ok(()));
                }
            }
        });
        tokio::time::timeout(Duration::from_secs(20), async {
            while root_rt.resolve_with_link("pi/back").await.is_err() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        let generation = |rt: &Shared| {
            rt.state.lock().unwrap().mesh.arbitration.values().map(|row| row.generation).collect::<Vec<_>>()
        };
        let before = generation(&peer_rt);
        let started = std::time::Instant::now();
        let large = tokio::spawn({
            let peer_rt = peer_rt.clone();
            async move { peer_rt.send("", "pi/target", &"x".repeat(500 * 1024), "", "").await }
        });
        tokio::time::sleep(Duration::from_millis(500)).await;
        let asked = std::time::Instant::now();
        let small = root_rt.send("", "pi/back", "hello", "", "").await.unwrap();
        let answered = std::time::Instant::now();
        eprintln!("answer behind the transfer: {:?}", answered - asked);
        assert_eq!(small["status"], "accepted", "{small}");
        let result = large.await.unwrap().unwrap();
        // Most of the transfer was still to come. An answer queued behind it
        // would have arrived about a round trip before its end. The throttle
        // sets this gap, not how busy the host is.
        let left = answered.elapsed();
        assert!(left > Duration::from_millis(700), "{left:?}");
        eprintln!("transfer: {:?}", started.elapsed());
        assert_eq!(result["status"], "accepted", "{result}");
        wait_for(|| (delivered.load(std::sync::atomic::Ordering::SeqCst) == 1).then_some(())).await;
        assert_eq!(generation(&peer_rt), before, "the link was replaced");
        stop_pair([&root_rt, &peer_rt], tasks, temp).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_large_body_over_a_slow_link_is_delivered_once_and_the_link_stays() {
        let (root_rt, peer_rt, _, temp, tasks) = supervised_pair(&[]).await;
        let port = bound_address(&root_rt).await.parse::<std::net::SocketAddr>().unwrap().port();
        let slow = crate::intercom::weak_link::start(
            ([127, 0, 0, 1], port).into(),
            Duration::from_millis(50),
            48 * 1024,
        )
        .await;
        let mut plugin = add_session(&root_rt, "pi/target");
        let delivered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = delivered.clone();
        tokio::spawn(async move {
            while let Some(push) = plugin.recv().await {
                if push.value.to_string().len() > 900 * 1024 {
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                if let Some(written) = push.written {
                    let _ = written.send(Ok(()));
                }
            }
        });
        super::super::peers::upsert_peer_addr(&peer_rt.cfg.state_dir, "", "", &slow.addr.to_string(), "lan", 1)
            .unwrap();
        peer_rt.state.lock().unwrap().mesh.peers_wake.notify_one();
        for rt in [&root_rt, &peer_rt] {
            wait_for(|| (rt.state.lock().unwrap().mesh.mesh_links == 1).then_some(())).await;
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            while peer_rt.resolve_with_link("pi/target").await.is_err() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        let generation = |rt: &Shared| {
            rt.state.lock().unwrap().mesh.arbitration.values().map(|row| row.generation).collect::<Vec<_>>()
        };
        let before = generation(&peer_rt);
        let result = peer_rt
            .send("", "pi/target", &"x".repeat(900 * 1024), "", "")
            .await
            .unwrap();
        assert_eq!(result["status"], "accepted", "{result}");
        // The answer says queued; the plugin is written to after it.
        wait_for(|| (delivered.load(std::sync::atomic::Ordering::SeqCst) != 0).then_some(())).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(delivered.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(generation(&peer_rt), before, "the link was replaced");
        stop_pair([&root_rt, &peer_rt], tasks, temp).await;
    }

    /// A session whose peer is the test: its ping is sent and unanswered.
    struct Pinged {
        clock: crate::clock::Clock,
        peer: tokio::sync::mpsc::Sender<Result<super::Message, tokio_tungstenite::tungstenite::Error>>,
        traffic: Arc<super::Traffic>,
        driver: tokio::task::JoinHandle<()>,
        temp: std::path::PathBuf,
    }

    async fn unanswered_ping() -> Pinged {
        let (mut rt, local, temp) = root_runtime();
        let clock = crate::clock::Clock::manual_for_test();
        clock.resume_at(1_000_000);
        Arc::get_mut(&mut rt).unwrap().clock = clock.clone();
        up(&rt);
        let work = new_work(&rt);
        let (peer, in_rx) = tokio::sync::mpsc::channel(8);
        let incoming = Box::pin(futures_util::stream::unfold(in_rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        }));
        let traffic = Arc::<super::Traffic>::default();
        let (driver, mut outgoing) =
            drive_test_traffic(&rt, local, work, TEST_PEER, 1, 64, super::pushes(), traffic.clone(), false, incoming);
        let ping = super::PING_INTERVAL.as_millis() as u64;
        armed(&clock, &[("intercom-mesh-ping", ping)]).await;
        clock.manual().unwrap().advance(ping);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(outgoing.recv().await, Some(super::Message::Ping(_))) {}
        })
        .await
        .expect("no ping");
        tokio::spawn(async move { while outgoing.recv().await.is_some() {} });
        let pinged = Pinged { clock, peer, traffic, driver, temp };
        pinged.waiting(super::PONG_WAIT_MS).await;
        pinged
    }

    impl Pinged {
        async fn waiting(&self, left: u64) {
            armed(&self.clock, &[("intercom-mesh-pong", left)]).await;
        }
        async fn closed(self) {
            tokio::time::timeout(Duration::from_secs(2), self.driver)
                .await
                .expect("the link stayed")
                .unwrap();
            std::fs::remove_dir_all(self.temp).unwrap();
        }
        async fn stays(self) {
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(!self.driver.is_finished(), "the link was closed");
            self.driver.abort();
            std::fs::remove_dir_all(self.temp).unwrap();
        }
    }

    #[test]
    fn a_dead_idle_link_is_found_in_thirty_seconds() {
        const { assert!(super::PING_INTERVAL_MS + super::PONG_WAIT_MS <= 30_000) };
    }

    #[tokio::test]
    async fn a_pong_slowed_by_a_weak_network_does_not_cost_the_link() {
        let link = unanswered_ping().await;
        // Retransmissions alone can take this long: nothing at all arrives.
        // In steps, so that no tick of our own comes late.
        for _ in 0..3 {
            link.clock.manual().unwrap().advance(5_000);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        link.stays().await;
    }

    #[tokio::test]
    async fn a_silent_peer_is_dropped_when_the_pong_is_overdue() {
        let link = unanswered_ping().await;
        link.clock.manual().unwrap().advance(super::PONG_WAIT_MS);
        link.closed().await;
    }

    #[tokio::test]
    async fn any_frame_from_the_peer_proves_it_alive() {
        let link = unanswered_ping().await;
        link.clock.manual().unwrap().advance(super::PONG_WAIT_MS - 1000);
        link.peer.send(Ok(super::Message::Pong(vec![0; 8].into()))).await.unwrap();
        link.waiting(super::PONG_WAIT_MS).await;
        link.clock.manual().unwrap().advance(super::PONG_WAIT_MS - 1000);
        link.stays().await;
    }

    #[tokio::test]
    async fn a_frame_still_arriving_proves_the_peer_alive() {
        let link = unanswered_ping().await;
        link.traffic.inbound.fetch_add(16 * 1024, std::sync::atomic::Ordering::Relaxed);
        link.clock.manual().unwrap().advance(super::PONG_WAIT_MS);
        link.waiting(super::PONG_WAIT_MS).await;
        link.stays().await;
    }

    #[tokio::test]
    async fn a_ping_behind_our_own_large_frame_is_not_overdue() {
        let link = unanswered_ping().await;
        link.traffic.outflow.lock().unwrap().add(1 << 20);
        link.clock.manual().unwrap().advance(super::PONG_WAIT_MS);
        link.waiting(super::PONG_WAIT_MS).await;
        link.stays().await;
    }

    #[tokio::test]
    async fn a_late_tick_of_our_own_is_not_silence_of_the_peer() {
        let link = unanswered_ping().await;
        // Asleep for a minute: the deadline is long past when we look.
        link.clock.manual().unwrap().advance(60_000);
        link.waiting(super::PONG_WAIT_MS).await;
        // Still silent afterwards: now it counts.
        link.clock.manual().unwrap().advance(super::PONG_WAIT_MS);
        link.closed().await;
    }

    /// The session of `unanswered_ping`, before its first ping is due.
    async fn idle_link() -> (Shared, Pinged, tokio::sync::mpsc::Receiver<super::Message>) {
        let (mut rt, local, temp) = root_runtime();
        let clock = crate::clock::Clock::manual_for_test();
        clock.resume_at(1_000_000);
        Arc::get_mut(&mut rt).unwrap().clock = clock.clone();
        up(&rt);
        let work = new_work(&rt);
        let (peer, in_rx) = tokio::sync::mpsc::channel(8);
        let incoming = Box::pin(futures_util::stream::unfold(in_rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        }));
        let traffic = Arc::<super::Traffic>::default();
        let (driver, outgoing) =
            drive_test_traffic(&rt, local, work, TEST_PEER, 1, 64, super::pushes(), traffic.clone(), false, incoming);
        armed(&clock, &[("intercom-mesh-ping", super::PING_INTERVAL_MS)]).await;
        (rt, Pinged { clock, peer, traffic, driver, temp }, outgoing)
    }

    async fn pinged_at_once(outgoing: &mut tokio::sync::mpsc::Receiver<super::Message>) -> Vec<u8> {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(super::Message::Ping(payload)) = outgoing.recv().await {
                    return payload.to_vec();
                }
            }
        })
        .await
        .expect("no ping on wake")
    }

    #[tokio::test]
    async fn waking_asks_a_healthy_link_and_keeps_it() {
        let (rt, link, mut outgoing) = idle_link().await;
        rt.woke();
        let ping = pinged_at_once(&mut outgoing).await;
        link.peer.send(Ok(super::Message::Pong(ping.into()))).await.unwrap();
        armed(&link.clock, &[("intercom-mesh-ping", super::PING_INTERVAL_MS)]).await;
        link.stays().await;
    }

    #[tokio::test]
    async fn waking_finds_a_dead_link_within_the_pong_wait() {
        let (rt, link, mut outgoing) = idle_link().await;
        rt.woke();
        pinged_at_once(&mut outgoing).await;
        link.waiting(super::WAKE_PONG_WAIT_MS).await;
        link.clock.manual().unwrap().advance(super::WAKE_PONG_WAIT_MS);
        link.closed().await;
    }
}
