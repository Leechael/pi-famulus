use super::handshake::{
    accept, dial, keep, Direction, HandshakeError, Keep, LocalIdentity, MeshStream,
};
use super::identity::{self, fingerprint, load_mesh, mesh_id, MeshIdentity, MeshStamp, SKEW_MS};
use crate::intercom::config::MeshPeer;
use crate::intercom::link::LinkId;
use crate::intercom::relay::{self, BACKOFF_MIN};
use crate::intercom::{Shared, State};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore};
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
pub const PING_INTERVAL_MS: u64 = 20_000;
pub const PONG_WAIT_MS: u64 = 20_000;
const PING_INTERVAL: Duration = Duration::from_millis(PING_INTERVAL_MS);
const PONG_WAIT: Duration = Duration::from_millis(PONG_WAIT_MS);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const REFUSAL_LOG_MS: u64 = 10_000;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HEALTHY_SESSION_MS: u64 = 30_000;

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
    pub legacy_disabled: bool,
    pub peers: Vec<PeerLive>,
    pub handshakes: u64,
    pub live_sockets: u64,
    pub mesh_links: usize,
    last_refusal: HashMap<String, u64>,
    pending_by_ip: HashMap<IpAddr, usize>,
    arbitration: HashMap<[u8; 32], Arbitration>,
    wake: Arc<Notify>,
    pub local_not_after: Option<u64>,
    pub stamp: MeshStamp,
}

impl Default for MeshLive {
    fn default() -> Self {
        Self {
            state: String::new(),
            reason: String::new(),
            listener: String::new(),
            listener_retry_at_ms: None,
            legacy_disabled: false,
            peers: Vec::new(),
            handshakes: 0,
            live_sockets: 0,
            mesh_links: 0,
            last_refusal: HashMap::new(),
            pending_by_ip: HashMap::new(),
            arbitration: HashMap::new(),
            wake: Arc::new(Notify::new()),
            local_not_after: None,
            stamp: MeshStamp::default(),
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
}

impl MeshLive {
    pub fn report(&self) -> Value {
        json!({
            "state": self.state,
            "reason": self.reason,
            "listener": self.listener,
            "listenerRetryAt": self.listener_retry_at_ms,
            "legacyRelay": if self.legacy_disabled { "disabled (mesh configured)" } else { "unchanged" },
            "handshakes": self.handshakes,
            "liveSockets": self.live_sockets,
            "liveGenerations": self.arbitration.len(),
            "meshLinks": self.mesh_links,
            "peers": self.peers.iter().map(|peer| json!({
                "address": peer.address,
                "pinned": peer.pinned,
                "configured": peer.configured,
                "state": peer.state,
                "reason": peer.reason,
                "fingerprint": peer.fingerprint,
                "name": peer.name,
                "retryAt": peer.retry_at_ms,
            })).collect::<Vec<_>>(),
        })
    }
}

pub(in crate::intercom) struct MeshSnapshot {
    pub local: Option<Arc<LocalIdentity>>,
    pub reason: &'static str,
    pub not_after: Option<u64>,
    pub stamp: MeshStamp,
}

pub(in crate::intercom) fn load_snapshot(cfg: &crate::intercom::config::Config) -> MeshSnapshot {
    let stamp = identity::mesh_stamp(&cfg.state_dir);
    match load_mesh(&cfg.state_dir.join("mesh")) {
        MeshIdentity::Ready(loaded) => MeshSnapshot {
            not_after: Some(loaded.not_after),
            local: Some(LocalIdentity::from_loaded(*loaded)),
            reason: "",
            stamp,
        },
        MeshIdentity::Absent => MeshSnapshot {
            local: None,
            reason: "absent",
            not_after: None,
            stamp,
        },
        MeshIdentity::Corrupt(reason) => MeshSnapshot {
            local: None,
            reason,
            not_after: None,
            stamp,
        },
    }
}

pub(in crate::intercom) fn mesh_configured(cfg: &crate::intercom::config::Config) -> bool {
    cfg.mesh.is_some()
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

pub async fn supervise(rt: Shared) {
    let mut stop = rt.stop.subscribe();
    loop {
        if *stop.borrow() {
            return;
        }
        let snapshot = load_snapshot(&rt.cfg);
        {
            let mut state = rt.state.lock().unwrap();
            state.mesh.stamp = snapshot.stamp.clone();
            state.mesh.local_not_after = snapshot.not_after;
            state.mesh.legacy_disabled = true;
        }
        if rt.cfg.local_only {
            set_inactive(&rt, "local_only");
            wait_stamp_or_stop(&rt, &mut stop, &snapshot.stamp).await;
            continue;
        }
        let Some(local) = snapshot.local else {
            set_inactive(&rt, snapshot.reason);
            wait_stamp_or_stop(&rt, &mut stop, &snapshot.stamp).await;
            continue;
        };
        run(rt.clone(), local).await;
    }
}

fn set_inactive(rt: &Shared, reason: &str) {
    let mut state = rt.state.lock().unwrap();
    state.mesh.state = "inactive".into();
    state.mesh.reason = reason.into();
    state.mesh.listener = "unbound".into();
    state.mesh.live_sockets = 0;
    for peer in &mut state.mesh.peers {
        if peer.state.starts_with("connected") {
            peer.state = "disconnected".into();
        }
    }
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

pub async fn run(rt: Shared, local: Arc<LocalIdentity>) {
    let Some(mesh) = rt.cfg.mesh.clone() else {
        return;
    };
    {
        let mut state = rt.state.lock().unwrap();
        state.mesh.state = "active".into();
        state.mesh.reason.clear();
        state.mesh.legacy_disabled = true;
        state.mesh.listener = if mesh.listen.is_empty() {
            "unbound".into()
        } else {
            "binding".into()
        };
        state.mesh.peers = mesh
            .peers
            .iter()
            .map(|peer| PeerLive {
                address: peer.address.clone(),
                pinned: !peer.key.is_empty(),
                configured: true,
                state: "connecting".into(),
                ..PeerLive::default()
            })
            .collect();
    }
    let inbound = Arc::new(tokio::sync::Mutex::new(JoinSet::new()));
    let mut stop = rt.stop.subscribe();
    let mut tasks = Vec::new();
    if !mesh.listen.is_empty() {
        let rt = rt.clone();
        let local = local.clone();
        let listen = mesh.listen.clone();
        let inbound = inbound.clone();
        tasks.push(tokio::spawn(async move {
            listener_loop(rt, local, listen, inbound).await;
        }));
    }
    for peer in mesh.peers {
        let rt = rt.clone();
        let local = local.clone();
        tasks.push(tokio::spawn(async move {
            dialer_loop(rt, local, peer).await;
        }));
    }
    let stamp = rt.state.lock().unwrap().mesh.stamp.clone();
    loop {
        if *stop.borrow() {
            break;
        }
        if identity::mesh_stamp(&rt.cfg.state_dir) != stamp {
            break;
        }
        tokio::select! {
            _ = stop.changed() => break,
            _ = rt.clock.sleep("intercom-mesh-stamp", Duration::from_millis(250)) => {}
        }
    }
    for task in tasks {
        task.abort();
        let _ = task.await;
    }
    let mut inbound = inbound.lock().await;
    inbound.abort_all();
    while inbound.join_next().await.is_some() {}
}

async fn listener_loop(
    rt: Shared,
    local: Arc<LocalIdentity>,
    listen: String,
    inbound: Arc<tokio::sync::Mutex<JoinSet<()>>>,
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
                let bound = listener
                    .local_addr()
                    .map(|addr| addr.to_string())
                    .unwrap_or(listen.clone());
                {
                    let mut state = rt.state.lock().unwrap();
                    state.mesh.listener = format!("listening {bound}");
                    state.mesh.listener_retry_at_ms = None;
                }
                loop {
                    if *stop.borrow() {
                        return;
                    }
                    tokio::select! {
                        _ = stop.changed() => return,
                        accepted = listener.accept() => {
                            match accepted {
                                Ok((tcp, peer_addr)) => {
                                    let _ = tcp.set_nodelay(true);
                                    let ip = peer_addr.ip();
                                    if !try_reserve_source(&rt, ip) {
                                        log_refusal(&rt, &ip.to_string(), "per-source pre-admission cap; dropping connection");
                                        drop(tcp);
                                        continue;
                                    }
                                    match slots.clone().try_acquire_owned() {
                                        Ok(permit) => {
                                            let rt = rt.clone();
                                            let release_rt = rt.clone();
                                            let local = local.clone();
                                            inbound.lock().await.spawn(async move {
                                                inbound_handshake(rt, local, tcp, ip, permit).await;
                                                release_source(&release_rt, ip);
                                            });
                                        }
                                        Err(_) => {
                                            release_source(&rt, ip);
                                            log_refusal(&rt, &ip.to_string(), "pre-admission cap; dropping connection");
                                            drop(tcp);
                                        }
                                    }
                                }
                                Err(error) => {
                                    log_refusal(&rt, "accept", &format!("accept error: {error}"));
                                    let (wait, next) = relay::next_backoff(delay);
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
                let (wait, next) = relay::next_backoff(delay);
                let retry_at = rt.clock.now_ms().saturating_add(wait.as_millis() as u64);
                {
                    let mut state = rt.state.lock().unwrap();
                    state.mesh.listener = format!("bind failed: {error}");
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

fn try_reserve_source(rt: &Shared, ip: IpAddr) -> bool {
    let mut state = rt.state.lock().unwrap();
    let held = state.mesh.pending_by_ip.entry(ip).or_insert(0);
    if *held >= per_source_limit() {
        return false;
    }
    *held += 1;
    true
}

fn release_source(rt: &Shared, ip: IpAddr) {
    let mut state = rt.state.lock().unwrap();
    if let Some(held) = state.mesh.pending_by_ip.get_mut(&ip) {
        *held = held.saturating_sub(1);
        if *held == 0 {
            state.mesh.pending_by_ip.remove(&ip);
        }
    }
}

async fn inbound_handshake(
    rt: Shared,
    local: Arc<LocalIdentity>,
    tcp: TcpStream,
    ip: IpAddr,
    permit: tokio::sync::OwnedSemaphorePermit,
) {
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
    match accept(tcp, local.clone(), now).await {
        Ok(established) => {
            drop(permit);
            admit(&rt, &local, established, None, true).await;
        }
        Err(error) => {
            drop(permit);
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

async fn dialer_loop(rt: Shared, local: Arc<LocalIdentity>, peer: MeshPeer) {
    let mut stop = rt.stop.subscribe();
    let mut delay = BACKOFF_MIN;
    loop {
        if *stop.borrow() {
            return;
        }
        if local_expired(&rt) {
            set_peer(&rt, &peer.address, |row| {
                row.state = "backoff".into();
                row.reason = "local credential expired".into();
            });
            tokio::select! {
                _ = stop.changed() => return,
                _ = rt.clock.sleep("intercom-mesh-dial", BACKOFF_MIN) => {}
            }
            continue;
        }
        set_peer(&rt, &peer.address, |row| {
            if row.state.starts_with("connected") {
                return;
            }
            row.state = "connecting".into();
            row.reason.clear();
            row.retry_at_ms = None;
        });
        let outcome = dial_once(&rt, local.clone(), &peer).await;
        match outcome {
            DialOutcome::Up { lived_ms, peer_id } => {
                if lived_ms >= HEALTHY_SESSION_MS {
                    delay = BACKOFF_MIN;
                }
                wait_before_redial(&rt, &mut stop, peer_id, delay).await;
            }
            DialOutcome::Lost { peer_id } => {
                wait_before_redial(&rt, &mut stop, peer_id, delay.max(BACKOFF_MIN)).await;
            }
            DialOutcome::SelfConnection => {
                mesh_log("self-connection; not retrying this peer until restart");
                set_peer(&rt, &peer.address, |row| {
                    row.state = "self".into();
                    row.reason = "self-connection".into();
                });
                let _ = stop.changed().await;
                return;
            }
            DialOutcome::Failed(reason) => {
                let (wait, next) = relay::next_backoff(delay);
                let retry_at = rt.clock.now_ms().saturating_add(wait.as_millis() as u64);
                set_peer(&rt, &peer.address, |row| {
                    row.state = "backoff".into();
                    row.reason = reason;
                    row.retry_at_ms = Some(retry_at);
                });
                delay = next;
                tokio::select! {
                    _ = stop.changed() => return,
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
    delay: Duration,
) {
    let wake = rt.state.lock().unwrap().mesh.wake.clone();
    while winner_up(rt, peer_id) {
        tokio::select! {
            _ = stop.changed() => return,
            _ = wake.notified() => {}
            _ = rt.clock.sleep("intercom-mesh-dial", BACKOFF_MIN) => {}
        }
        if *stop.borrow() {
            return;
        }
    }
    let wait = delay.max(BACKOFF_MIN);
    let retry_at = rt.clock.now_ms().saturating_add(wait.as_millis() as u64);
    // Keep the configured row's backoff visible after a short-lived link.
    tokio::select! {
        _ = stop.changed() => {},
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
    Up { lived_ms: u64, peer_id: [u8; 32] },
    Lost { peer_id: [u8; 32] },
    SelfConnection,
    Failed(String),
}

async fn dial_once(rt: &Shared, local: Arc<LocalIdentity>, peer: &MeshPeer) -> DialOutcome {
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
    let expected = pin_bytes(&peer.key);
    let now = rt.clock.now_ms();
    match dial(tcp, local.clone(), expected, now).await {
        Ok(established) => {
            let peer_id = mesh_id(&established.admitted.peer_spki);
            match admit(rt, &local, established, Some(peer.address.clone()), false).await {
                AdmitEnd::Kept { lived_ms } => DialOutcome::Up { lived_ms, peer_id },
                AdmitEnd::Lost => DialOutcome::Lost { peer_id },
            }
        }
        Err(HandshakeError::SelfConnection) => DialOutcome::SelfConnection,
        Err(error) => DialOutcome::Failed(format!("{error:?}")),
    }
}

fn pin_bytes(key: &str) -> Option<Vec<u8>> {
    if key.is_empty() {
        return None;
    }
    let bytes = decode_hex(key).ok()?;
    if identity::raw_from_spki(&bytes).is_some() || bytes.len() == 32 {
        Some(bytes)
    } else {
        None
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
    Kept { lived_ms: u64 },
    Lost,
}

async fn admit(
    rt: &Shared,
    local: &Arc<LocalIdentity>,
    established: super::handshake::Established,
    configured_address: Option<String>,
    inbound: bool,
) -> AdmitEnd {
    wait_admit_gate().await;
    let admitted = established.admitted;
    let mut stream = established.stream;
    if *rt.stop.subscribe().borrow() {
        close_replaced(&mut stream).await;
        return AdmitEnd::Lost;
    }
    let peer_spki = admitted.peer_spki.clone();
    let peer_id = mesh_id(&peer_spki);
    let id = LinkId::Mesh(peer_id);
    let name = sanitise_peer_name(&admitted.peer_name);
    let fp = fingerprint(&peer_spki);
    let direction = admitted.direction;
    let not_after = admitted.credential_not_after;
    let pinned = configured_address
        .as_ref()
        .and_then(|address| {
            rt.cfg.mesh.as_ref().and_then(|mesh| {
                mesh.peers
                    .iter()
                    .find(|peer| &peer.address == address)
                    .map(|peer| !peer.key.is_empty())
            })
        })
        .unwrap_or_else(|| {
            rt.cfg.mesh.as_ref().is_some_and(|mesh| {
                mesh.peers.iter().any(|peer| {
                    pin_bytes(&peer.key).is_some_and(|key| pinned_equals(&key, &peer_spki))
                })
            })
        });
    let mut reject = false;
    let generation = {
        let mut state = rt.state.lock().unwrap();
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
                    settle_superseded(&mut state, existing.id);
                }
            } else if inbound {
                reject = false;
                settle_superseded(&mut state, existing.id);
            } else {
                settle_superseded(&mut state, existing.id);
            }
        }
        if reject {
            let live = state.mesh.arbitration.get(&peer_id).map(|row| {
                if row.direction == Direction::Inbound {
                    "connected-inbound"
                } else {
                    "connected-outbound"
                }
            });
            attach_status(
                &mut state.mesh,
                configured_address.clone(),
                fp.clone(),
                name.clone(),
                pinned,
                live,
            );
            0
        } else {
            let generation = state
                .mesh
                .arbitration
                .get(&peer_id)
                .map(|row| row.generation.wrapping_add(1))
                .unwrap_or(1);
            state.links.insert(id);
            state.links.get_mut(id).connection.generation = generation;
            state.mesh.arbitration.insert(
                peer_id,
                Arbitration {
                    generation,
                    direction,
                    started_ms: now,
                    id,
                },
            );
            state.mesh.live_sockets = state.mesh.live_sockets.saturating_add(1);
            state.mesh.mesh_links = state.links.mesh_count();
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
            );
            generation
        }
    };
    if reject {
        close_replaced(&mut stream).await;
        return AdmitEnd::Lost;
    }
    let started = rt.clock.now_ms();
    session(rt.clone(), id, stream, peer_id, fp, not_after, generation).await;
    let lived_ms = rt.clock.now_ms().saturating_sub(started);
    AdmitEnd::Kept { lived_ms }
}

fn pinned_equals(expected: &[u8], peer_spki: &[u8]) -> bool {
    expected == peer_spki || (expected.len() == 32 && mesh_id(peer_spki).as_slice() == expected)
}

fn settle_superseded(state: &mut State, id: LinkId) {
    // 4a: unwritten waiters become `unavailable`; possibly-written become `unknown`.
    if state.links.contains(id) {
        state.links.clear_connection(id);
    }
    state.mesh.wake.notify_waiters();
}

fn attach_status(
    live: &mut MeshLive,
    configured_address: Option<String>,
    fp: String,
    name: String,
    pinned: bool,
    connected: Option<&str>,
) {
    let addr_idx = configured_address.as_ref().and_then(|address| {
        live.peers
            .iter()
            .position(|peer| peer.configured && &peer.address == address)
    });
    let fp_idx = live
        .peers
        .iter()
        .position(|peer| !fp.is_empty() && peer.fingerprint == fp);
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
        row.name = name;
        if let Some(state) = connected {
            row.state = state.into();
            row.reason.clear();
            row.retry_at_ms = None;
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
            name,
            ..PeerLive::default()
        });
    }
    if live
        .peers
        .iter()
        .any(|peer| peer.configured && peer.fingerprint == fp)
    {
        live.peers
            .retain(|peer| peer.configured || peer.fingerprint != fp);
    }
}

fn set_peer(rt: &Shared, address: &str, update: impl FnOnce(&mut PeerLive)) {
    let mut state = rt.state.lock().unwrap();
    if let Some(peer) = state
        .mesh
        .peers
        .iter_mut()
        .find(|peer| peer.configured && peer.address == address)
    {
        update(peer);
    }
}

async fn session(
    rt: Shared,
    id: LinkId,
    mut stream: MeshStream,
    peer_id: [u8; 32],
    fp: String,
    not_after: u64,
    generation: u64,
) {
    let wake = rt.state.lock().unwrap().mesh.wake.clone();
    let mut stop = rt.stop.subscribe();
    if *stop.borrow() {
        close_replaced(&mut stream).await;
        teardown(&rt, id, peer_id, &fp, generation);
        return;
    }
    let expiry = not_after.saturating_add(SKEW_MS);
    let mut ping_deadline = rt
        .clock
        .now_ms()
        .saturating_add(PING_INTERVAL.as_millis() as u64);
    let mut pong_deadline: Option<u64> = None;
    loop {
        if stale_generation(&rt, peer_id, generation) {
            close_replaced(&mut stream).await;
            end_session(&rt, id, peer_id, &fp, generation);
            return;
        }
        let now = rt.clock.now_ms();
        if now >= expiry {
            close_protocol(&mut stream).await;
            teardown(&rt, id, peer_id, &fp, generation);
            return;
        }
        let until_ping = Duration::from_millis(ping_deadline.saturating_sub(now).max(1));
        let until_expiry = Duration::from_millis(expiry.saturating_sub(now).max(1));
        let until_pong =
            pong_deadline.map(|at| Duration::from_millis(at.saturating_sub(now).max(1)));
        tokio::select! {
            _ = wake.notified() => continue,
            _ = stop.changed() => {
                let _ = timed_send(&rt, &mut stream, Message::Close(None)).await;
                teardown(&rt, id, peer_id, &fp, generation);
                return;
            }
            _ = rt.clock.sleep("intercom-mesh-expiry", until_expiry) => {
                close_protocol(&mut stream).await;
                teardown(&rt, id, peer_id, &fp, generation);
                return;
            }
            _ = rt.clock.sleep("intercom-mesh-pong", until_pong.unwrap_or(Duration::from_secs(365 * 86400))), if pong_deadline.is_some() => {
                teardown(&rt, id, peer_id, &fp, generation);
                return;
            }
            _ = rt.clock.sleep("intercom-mesh-ping", until_ping), if pong_deadline.is_none() => {
                if timed_send(&rt, &mut stream, Message::Ping(Vec::new().into())).await.is_err() {
                    teardown(&rt, id, peer_id, &fp, generation);
                    return;
                }
                pong_deadline = Some(rt.clock.now_ms().saturating_add(PONG_WAIT.as_millis() as u64));
            }
            incoming = stream.next() => {
                match incoming {
                    Some(Ok(Message::Ping(payload))) => {
                        if timed_send(&rt, &mut stream, Message::Pong(payload)).await.is_err() {
                            teardown(&rt, id, peer_id, &fp, generation);
                            return;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {
                        pong_deadline = None;
                        ping_deadline = rt.clock.now_ms().saturating_add(PING_INTERVAL.as_millis() as u64);
                    }
                    Some(Ok(Message::Text(_) | Message::Binary(_))) => {
                        close_protocol(&mut stream).await;
                        teardown(&rt, id, peer_id, &fp, generation);
                        return;
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        teardown(&rt, id, peer_id, &fp, generation);
                        return;
                    }
                    Some(Ok(Message::Frame(_))) => {}
                }
            }
        }
    }
}

async fn timed_send(rt: &Shared, stream: &mut MeshStream, message: Message) -> Result<(), ()> {
    tokio::select! {
        result = stream.send(message) => result.map_err(|_| ()),
        _ = rt.clock.sleep("intercom-mesh-write", WRITE_TIMEOUT) => Err(()),
    }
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

fn teardown(rt: &Shared, id: LinkId, peer_id: [u8; 32], fp: &str, generation: u64) {
    end_session(rt, id, peer_id, fp, generation);
}

fn end_session(rt: &Shared, id: LinkId, peer_id: [u8; 32], fp: &str, generation: u64) {
    let mut state = rt.state.lock().unwrap();
    state.mesh.live_sockets = state.mesh.live_sockets.saturating_sub(1);
    let current = state
        .mesh
        .arbitration
        .get(&peer_id)
        .map(|row| row.generation);
    if current != Some(generation) {
        state.mesh.wake.notify_waiters();
        return;
    }
    state.mesh.arbitration.remove(&peer_id);
    if state.links.contains(id) {
        state.links.clear_connection(id);
        state.links.remove(id);
    }
    state.mesh.mesh_links = state.links.mesh_count();
    if let Some(peer) = state
        .mesh
        .peers
        .iter_mut()
        .find(|peer| peer.fingerprint == fp)
    {
        if peer.state.starts_with("connected") {
            peer.state = "disconnected".into();
        }
    }
    state.mesh.wake.notify_waiters();
}

async fn close_protocol(stream: &mut MeshStream) {
    let _ = stream
        .close(Some(CloseFrame {
            code: CloseCode::Protocol,
            reason: "protocol error".into(),
        }))
        .await;
}

async fn close_replaced(stream: &mut MeshStream) {
    let _ = stream
        .close(Some(CloseFrame {
            code: CloseCode::Normal,
            reason: "replaced".into(),
        }))
        .await;
}

fn sanitise_peer_name(name: &str) -> String {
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
        if now.saturating_sub(*state.mesh.last_refusal.get(ip).unwrap_or(&0)) < REFUSAL_LOG_MS {
            return;
        }
        state.mesh.last_refusal.insert(ip.to_string(), now);
    }
    mesh_log(&format!("{ip}: {message}"));
}

fn mesh_log(message: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "intercom mesh: {message}");
}

#[cfg(test)]
mod tests {
    use super::sanitise_peer_name;

    #[test]
    fn sanitise_strips_bidi_and_zero_width() {
        assert_eq!(sanitise_peer_name("ok\u{202E}bad\u{200B}"), "okbad");
        assert_eq!(sanitise_peer_name("plain"), "plain");
    }
}
