// `configure` refuses on Windows, so the Unix-socket native adapters below are
// compiled there but unreachable.
#![cfg_attr(
    windows,
    allow(dead_code, unused_imports, unused_mut, unused_variables)
)]
pub mod cli;
pub mod config;
mod deliveries;
mod endpoints;
pub(crate) mod delivery;
pub(crate) mod envelope;
pub(crate) mod frame;
mod herdr;
mod http;
mod idle;
mod ingress;
mod link;
mod link_rpc;
mod liveness;
mod localrpc;
pub mod mesh;
pub mod native;
pub mod port;
mod engine;
pub(crate) mod prekey;
mod replay;
pub(crate) mod relay_link;
#[cfg(test)]
pub(crate) mod weak_link;
mod service;
mod tls;
mod webhook;

use config::Config;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};

/// Bounds alias retirement and publication cleanup so a wedged native peer
/// cannot hold daemon exit or an upgrade.
const NATIVE_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// Set by test harnesses that run managers without the messaging bridge, so
/// they never bind the shared default intercom socket.
pub const DISABLE_ENV: &str = "PI_FAMULUS_NO_INTERCOM";
/// Why Windows runs no bridge.
const NO_BRIDGE_ON_WINDOWS: &str = "intercom native adapters support Linux/macOS only";
/// The manager's messaging bridge: Famulus `config.json` only. Messaging has
/// no on/off setting, so every home gets a bridge; the only refusals are
/// [`DISABLE_ENV`] and Windows.
pub fn bridge_config(home: &std::path::Path) -> Result<Config, String> {
    if std::env::var_os(DISABLE_ENV).is_some() {
        return Err(format!("disabled by {DISABLE_ENV}"));
    }
    let config = Config::load(home, &cli::Options::without_overrides())?;
    if cfg!(windows) {
        return Err(NO_BRIDGE_ON_WINDOWS.into());
    }
    Ok(config)
}
/// Whether `bridge_error` says the bridge is off on purpose ([`DISABLE_ENV`],
/// or Windows) instead of having failed to start. Off on purpose is reported
/// as `inactive` / `E_INTERCOM_DISABLED` with no error; a failure is
/// `unavailable` / `E_INTERCOM_UNAVAILABLE` and carries its reason.
pub fn bridge_off_on_purpose(bridge_error: &str) -> bool {
    bridge_error.starts_with("disabled by")
        || bridge_error == NO_BRIDGE_ON_WINDOWS
        || bridge_error == BRIDGE_ELSEWHERE
}
/// Why a home has no bridge while another home of the same user runs it.
/// Homes that set no `sock` share the per-user default socket, and one daemon
/// holds it: there is one bridge per user there. The home without it is not
/// broken. It shows this reason, and it tries again whenever one of its
/// sessions asks for messaging (`daemon::encode_bridge_down`).
pub const BRIDGE_ELSEWHERE: &str =
    "another pi-famulus home of this user runs the messaging bridge; this home gets it when that one stops";
/// What a status shows as its error while no bridge runs: nothing for a
/// bridge that is switched off (harness, Windows), the reason when another
/// home has it, the failure otherwise.
pub fn bridge_error_shown(bridge_error: &str) -> &str {
    if bridge_error != BRIDGE_ELSEWHERE && bridge_off_on_purpose(bridge_error) {
        ""
    } else {
        bridge_error
    }
}
/// Whether a mesh that is not running for `mesh_reason` is simply a machine
/// with no mesh identity, no relay and no mesh peers configured. Its sessions
/// message each other and nothing asked for more, so it is reported the way
/// `localOnly` is: no error, the mesh shown as not running. With a relay or
/// peers configured the missing identity stays a problem: whoever wrote them
/// meant to reach other machines, and neither works without the credential.
fn local_by_default(cfg: &Config, mesh_reason: &str) -> bool {
    !cfg.local_only
        && cfg.relay.is_none()
        && cfg.mesh.as_ref().is_none_or(|mesh| mesh.peers.is_empty())
        && mesh_reason == "absent"
}

pub fn offline_network_status(home: &std::path::Path, bridge_error: &str) -> crate::proto::NetworkStatusOk {
    let cfg = Config::load(home, &cli::Options::without_overrides()).unwrap_or_default();
    let name = cfg.display_name();
    let machine = format!("{name}@{}", config::hostname());
    let mesh_dir = cfg.state_dir.join("mesh");
    let loaded = mesh::identity::load_mesh(&mesh_dir);
    // In a mesh this machine goes by its device name there, unless it keeps
    // out of the mesh, as its daemon then does too.
    let name = match &loaded {
        mesh::identity::MeshIdentity::Ready(l) if !cfg.local_only => {
            mesh::transport::device_label(&l.name, l.device.spki())
        }
        _ => name,
    };
    let (mesh_id, device_fp, is_root, cred_kind, not_after, reason) = match loaded {
        mesh::identity::MeshIdentity::Ready(l) => (
            mesh::identity::fingerprint(&l.root_spki),
            mesh::identity::fingerprint(l.device.spki()),
            l.root.is_some(),
            match l.kind {
                mesh::identity::CredentialKind::First => "first".into(),
                mesh::identity::CredentialKind::Member => "member".into(),
            },
            Some(l.not_after),
            String::new(),
        ),
        mesh::identity::MeshIdentity::Absent => (
            String::new(),
            String::new(),
            false,
            String::new(),
            None,
            "absent".into(),
        ),
        mesh::identity::MeshIdentity::Corrupt(r) => (
            String::new(),
            String::new(),
            false,
            String::new(),
            None,
            format!("corrupt: {r}"),
        ),
    };
    let reason = if local_by_default(&cfg, &reason) { String::new() } else { reason };
    let book = mesh::peers::load_peers(&cfg.state_dir);
    let static_peers = cfg.mesh.as_ref().map(|m| m.peers.clone()).unwrap_or_default();
    let targets = mesh::peers::merged_dial_targets(&static_peers, &book, &device_fp);
    let peers = targets
        .into_iter()
        .map(|t| {
            let recorded = book.record_for(&t.fingerprint, &t.peer.address);
            let all_addrs = recorded
                .map(|r| {
                    r.addresses
                        .iter()
                        .map(|a| crate::proto::PeerAddrInfo {
                            addr: a.addr.clone(),
                            source: a.source.clone(),
                            last_seen_ms: a.last_seen_ms,
                        })
                        .collect()
                })
                .unwrap_or_default();
            crate::proto::PeerDetailStatus {
                name: t.name,
                fingerprint: t.fingerprint,
                address: t.peer.address,
                all_addrs,
                source: t.source,
                state: "offline".into(),
                reason: String::new(),
                pinned: !t.peer.key.is_empty(),
                configured: t.configured,
                last_seen_ms: t.last_seen_ms,
                retry_at_ms: None,
                remote_sessions: 0,
                tls_kx: String::new(),
                rtt_ms: None,
                wire: None,
                remote_ip: String::new(),
                paused: t.paused,
            }
        })
        .collect();
    let relay = match &cfg.relay {
        Some(config::RelaySection::Valid(r)) => Some(crate::proto::RelayDetailStatus {
            url: r.url().to_string(),
            pin: r.key().to_string(),
            state: "offline".into(),
            reason: String::new(),
            retry_at_ms: None,
            tls_kx: String::new(),
            rtt_ms: None,
            transport: match r.transport() {
                "https" => "https-ws".into(),
                "ohttp" => "ohttp".into(),
                _ => "rpk-ws".into(),
            },
        }),
        Some(config::RelaySection::Invalid(_)) => Some(crate::proto::RelayDetailStatus {
            url: String::new(),
            pin: String::new(),
            state: "disabled".into(),
            reason: "InvalidRelayConfig: use wss://host[:port]/relay/v1 and a SHA-256 SPKI pin".into(),
            retry_at_ms: None,
            tls_kx: String::new(),
            rtt_ms: None,
            transport: String::new(),
        }),
        None => None,
    };
    let disabled = bridge_off_on_purpose(bridge_error);
    let state = if cfg.local_only {
        "localOnly"
    } else if disabled || bridge_error.is_empty() {
        "inactive"
    } else {
        "unavailable"
    };
    crate::proto::NetworkStatusOk {
        // No bridge is running: that is the only case this function describes.
        enabled: false,
        state: state.into(),
        local_only: cfg.local_only,
        name,
        machine,
        error: bridge_error_shown(bridge_error).to_string(),
        mesh: Some(crate::proto::MeshDetailStatus {
            state: "inactive".into(),
            reason,
            mesh_id,
            root_device_fp: if is_root { device_fp.clone() } else { String::new() },
            device_fp,
            is_root,
            credential_kind: cred_kind,
            credential_not_after_ms: not_after,
            renewal_due_at_ms: None,
            listen: cfg.effective_mesh_listen().to_string(),
            advertised_addrs: Vec::new(),
            lan_discovery: if cfg.lan_discovery_enabled() { "enabled".into() } else { "off".into() },
        }),
        relay,
        peers,
        remote_sessions: Vec::new(),
    }
}
pub use deliveries::CarriedInjection;
/// Injection dedup entries carried across an in-place upgrade; the next `start`
/// seeds its dedup table from them so a relay redelivery is not injected twice.
static CARRIED_DEDUP: Mutex<Vec<CarriedInjection>> = Mutex::new(Vec::new());
pub fn carry_dedup(entries: Vec<CarriedInjection>) {
    *CARRIED_DEDUP.lock().unwrap() = entries;
}
pub fn carried_dedup() -> Vec<CarriedInjection> {
    CARRIED_DEDUP.lock().unwrap().clone()
}
pub type Shared = Arc<Runtime>;

pub(crate) use replay::valid_device_session as device_session_id;
pub struct Push {
    pub value: Value,
    pub written: Option<oneshot::Sender<Result<(), String>>>,
    pub fence: Option<tokio::sync::OwnedMutexGuard<()>>,
}
impl From<Value> for Push {
    fn from(value: Value) -> Self {
        Self {
            value,
            written: None,
            fence: None,
        }
    }
}
pub struct Session {
    pub value: Value,
    pub owner: u64,
    pub epoch: u64,
    pub tx: mpsc::Sender<Push>,
    pub disconnect: Option<watch::Sender<bool>>,
    pub caps: HashSet<String>,
    pub idle_since: Option<u64>,
}
#[derive(Clone)]
pub struct Delivery {
    pub token: Arc<()>,
    pub origin: String,
    pub target: String,
    pub native_id: String,
    pub status: String,
    pub updated_at: u64,
    pub lease_at: u64,
    pub approval_pin: bool,
    pub retry_at: u64,
    pub retry_delay: u64,
    pub forwarding: bool,
    pub drop_reason: String,
    reply_link: Option<link::LinkId>,
    outbound_link: Option<link::LinkId>,
    pub remote_native: bool,
    relay_authority: bool,
    pub target_endpoint: Option<Value>,
    pub origin_endpoint: Option<Value>,
    pub reply_endpoint: Option<Value>,
}
/// A relay-created Herdr workspace and the origin machine (the
/// `origin_machine` frame field) that created it. Like idle-frame provenance,
/// the origin is asserted by the sending daemon over its relay connection and
/// trusted at device level, not authenticated per frame.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RelayWorkspace {
    pub id: String,
    pub origin: String,
}
pub struct State {
    pub sessions: HashMap<String, Session>,
    pub unpublished: HashMap<String, (Value, bool)>,
    pub exited: HashSet<String>,
    pub messages: HashMap<String, Delivery>,
    pub history: HashSet<String>,
    pub pending_local: HashSet<String>,
    /// Herdr workspaces a relay peer created, with the origin machine that
    /// created each; only that origin may extend or close them.
    pub relay_workspaces: HashSet<RelayWorkspace>,
    /// Sessions the MCP `start_session` tool created on this daemon.
    created: Vec<http::CreatedSession>,
    /// A `serve` or `top` lease holds the manager (status reports it).
    pub supervised: bool,
    pub pending_remote: HashSet<String>,
    pub incoming: deliveries::InjectionDedup,
    pub subscriptions: HashMap<String, Idle>,
    pub idle_stable: HashMap<String, u64>,
    pub next_epoch: u64,
    pub next_conn: u64,
    links: link::Links,
    pub aliases: HashMap<String, String>,
    pub mcp_status: String,
    pub native_status: String,
    mesh: mesh::transport::MeshLive,
}
#[derive(Clone)]
pub struct Idle {
    pub watcher: String,
    pub target: String,
    pub mode: String,
    pub status: String,
    pub updated_at: u64,
    pub created: u64,
    pub epoch: Option<u64>,
    pub backend: String,
    pub remote_origin: String,
    pub remote_machine: String,
    remote_link: Option<link::LinkId>,
    pub native: bool,
    pub source_identity: String,
    pub admitting: bool,
    pub superseded: bool,
}
impl State {
    pub(in crate::intercom) fn retains_mesh_link(&self, id: link::LinkId) -> bool {
        let Some(link) = self.links.try_get(id) else {
            return false;
        };
        if !link.mesh_configured.is_empty() || !link.control_outbox.is_empty() {
            return true;
        }
        self.subscriptions.values().any(|record| {
            record.remote_link == Some(id)
                && (record.status == "subscribed" || record.admitting)
        })
    }

    /// Whether a receipt waits for the device of the link `id` that the
    /// connection the link uses may write.
    pub(in crate::intercom) fn receipt_waits(&self, id: link::LinkId) -> bool {
        self.links.try_get(id).is_some_and(|link| {
            let connection = &link.connection;
            self.mesh.receipts.waits(id, &connection.mesh_root, connection.generation)
        })
    }

    /// Hands the next of them to the connection `generation` of the link.
    /// `ping` is the one that follows the receipt on the socket, when the
    /// connection writes it now and does not put it in its inbox.
    pub(in crate::intercom) fn take_receipt(
        &mut self,
        id: link::LinkId,
        generation: u64,
        ping: Option<u64>,
    ) -> Option<Value> {
        let link = self.links.try_get(id).filter(|link| link.connection.generation == generation)?;
        self.mesh.receipts.take(id, &link.connection.mesh_root, generation, ping)
    }
}
pub struct Runtime {
    pub cfg: Config,
    pub clock: crate::clock::Clock,
    persistence: replay::Persistence,
    pub machine: String,
    pub state: Mutex<State>,
    pub stop: watch::Sender<bool>,
    pub closing: watch::Sender<bool>,
    pub rpc_tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    pub native: native::Native,
    pub tool_status: tokio::sync::OnceCell<Value>,
    pub mcp_url: Mutex<String>,
}
pub struct Running {
    pub runtime: Shared,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    #[cfg(unix)]
    socket_identity: (u64, u64),
    supervision: Option<Supervision>,
    config: Config,
}
/// Capabilities that run only while the manager is Supervised (`serve` or
/// `top` holds a lease): the Codex adapters and MCP.
struct Supervision {
    stop: watch::Sender<bool>,
    mcp: Option<tokio::task::JoinHandle<()>>,
    adapters: Vec<tokio::task::JoinHandle<()>>,
}
impl Running {
    /// The configuration this bridge was started from.
    pub fn config(&self) -> &Config {
        &self.config
    }
    pub fn supervised(&self) -> bool {
        self.supervision.is_some()
    }
    /// Starts the Supervised-only capabilities; idempotent.
    pub async fn supervise(&mut self) {
        if self.supervision.is_some() {
            return;
        }
        let runtime = &self.runtime;
        let (stop, _) = watch::channel(false);
        let adapters = native::start_codex(runtime, stop.subscribe()).await;
        let mut mcp = None;
        if !runtime.cfg.mcp_listen.is_empty() {
            let started = if runtime.cfg.mcp_token.trim().is_empty() {
                Err(runtime
                    .state
                    .lock()
                    .unwrap()
                    .mcp_status
                    .strip_prefix("error: ")
                    .unwrap_or("MCP token unavailable")
                    .to_string())
            } else {
                http::start(runtime.clone(), stop.subscribe()).await
            };
            match started {
                Ok(task) => {
                    runtime.state.lock().unwrap().mcp_status = "running".into();
                    mcp = Some(task);
                }
                Err(error) => {
                    runtime.state.lock().unwrap().mcp_status = format!("error: {error}");
                    eprintln!("intercom MCP: {error}");
                }
            }
        }
        self.supervision = Some(Supervision {
            stop,
            mcp,
            adapters,
        });
        runtime.state.lock().unwrap().supervised = true;
    }
    /// Stops the Supervised-only capabilities when the last lease is gone.
    pub async fn unsupervise(&mut self) {
        let Some(supervision) = self.supervision.take() else {
            return;
        };
        supervision.stop.send_replace(true);
        if let Some(mut mcp) = supervision.mcp {
            if tokio::time::timeout(NATIVE_CLOSE_TIMEOUT, &mut mcp)
                .await
                .is_err()
            {
                mcp.abort();
            }
        }
        // A later lease must not overlap the previous adapters.
        for adapter in supervision.adapters {
            adapter.abort();
            let _ = adapter.await;
        }
        self.runtime.native.stop_codex();
        let mut state = self.runtime.state.lock().unwrap();
        state.supervised = false;
        // A token that could not be generated stays reported; a stopped or
        // failed listener is simply off while self-managed.
        if !state.mcp_status.starts_with("error: MCP token") {
            state.mcp_status = "disabled".into();
        }
        drop(state);
        self.runtime.mcp_url.lock().unwrap().clear();
    }
    /// Shuts down, then returns the injection dedup table once in-flight
    /// injections have recorded their outcomes, for an upgrade to carry.
    pub async fn shutdown_for_handover(self) -> Vec<CarriedInjection> {
        let runtime = self.runtime.clone();
        self.shutdown().await;
        // The bridge that starts next never had an identity that is gone by
        // now, so this one says it was lost.
        mesh::transport::report_lost_identity(&runtime);
        let settled = tokio::time::timeout(Duration::from_secs(2), async {
            while runtime.state.lock().unwrap().incoming.injecting() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        if settled.is_err() {
            eprintln!("intercom: in-flight injections outlived shutdown; carrying without them");
        }
        let carried = runtime.state.lock().unwrap().incoming.carried();
        carried
    }
    pub async fn shutdown(mut self) {
        self.runtime.drain().await;
        self.unsupervise().await;
        self.runtime.stop.send_replace(true);
        let connections = std::mem::take(&mut *self.runtime.rpc_tasks.lock().unwrap());
        for connection in &connections {
            connection.abort();
        }
        for connection in connections {
            let _ = connection.await;
        }
        if tokio::time::timeout(NATIVE_CLOSE_TIMEOUT, self.runtime.native.close())
            .await
            .is_err()
        {
            eprintln!("intercom native: close timed out");
        }
        for mut task in self.tasks {
            match tokio::time::timeout(NATIVE_CLOSE_TIMEOUT, &mut task).await {
                Ok(_) => {}
                Err(_) => {
                    task.abort();
                    let _ = task.await;
                }
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if let Ok(m) = std::fs::symlink_metadata(&self.runtime.cfg.sock) {
                if (m.dev(), m.ino()) == self.socket_identity {
                    let _ = std::fs::remove_file(&self.runtime.cfg.sock);
                }
            }
        }
    }
}
impl Runtime {
    /// What this machine is called: its device name in the mesh it is part
    /// of, else `messaging.name` or the hostname.
    fn device_name(&self) -> String {
        let label = self.state.lock().unwrap().mesh.local_label();
        if label.is_empty() {
            self.cfg.display_name()
        } else {
            label
        }
    }

    /// User-facing mesh & relay state, connected peers, and any startup/listener error.
    pub fn messaging_status(&self) -> crate::proto::MessagingStatus {
        let name = self.device_name();
        let (relay_url, relay_invalid) = match &self.cfg.relay {
            Some(config::RelaySection::Valid(r)) => (r.url().to_string(), false),
            Some(config::RelaySection::Invalid(_)) => (String::new(), true),
            None => (String::new(), false),
        };
        let (mesh_state, connected_peers, known_peers, bound, mesh_error, mesh_fatal, relay_status, local_default) = {
            let state = self.state.lock().unwrap();
            let mesh = &state.mesh;
            let relay_status = state.incoming.replay.relay_status.clone();
            if self.cfg.local_only {
                ("localOnly".to_string(), 0, 0, None, String::new(), false, relay_status, false)
            } else if mesh.state == "active" {
                let bind_failed = mesh.listener.starts_with("bind failed:");
                let err = if bind_failed {
                    format!("mesh listener {}", mesh.listener)
                } else {
                    String::new()
                };
                (
                    "active".to_string(),
                    mesh.mesh_links,
                    mesh.peers.len(),
                    mesh.bound,
                    err,
                    bind_failed,
                    relay_status,
                    false,
                )
            } else {
                let local_default = local_by_default(&self.cfg, &mesh.reason);
                let (err, fatal) = match mesh.reason.as_str() {
                    "" => (String::new(), false),
                    "absent" if local_default => (String::new(), false),
                    "absent" => ("mesh identity is missing".into(), false),
                    reason => (format!("mesh identity unavailable: {reason}"), true),
                };
                // The mesh sub-state stays `inactive`: it is not running.
                ("inactive".to_string(), 0, mesh.peers.len(), None, err, fatal, relay_status, local_default)
            }
        };
        let relay_state = if self.cfg.relay.is_none() {
            "off".to_string()
        } else if relay_status.state.is_empty() {
            "starting".to_string()
        } else {
            relay_status.state.to_string()
        };
        let relay_reason = if relay_invalid {
            "InvalidRelayConfig: use wss://host[:port]/relay/v1 and a SHA-256 SPKI pin".to_string()
        } else {
            relay_status.reason.to_string()
        };
        let overall = if self.cfg.local_only || local_default {
            "localOnly"
        } else if mesh_state == "active" || relay_state == "connected" {
            "active"
        } else if relay_invalid || mesh_fatal {
            "unavailable"
        } else {
            "inactive"
        };
        let error = if !mesh_error.is_empty() {
            mesh_error
        } else if relay_invalid || matches!(relay_state.as_str(), "disabled" | "retrying") {
            relay_reason.clone()
        } else {
            String::new()
        };
        let listen = self.cfg.effective_mesh_listen().to_string();
        let advertised_addrs = if mesh_state == "active" {
            mesh::net::advertised_addrs(&listen, bound)
        } else {
            Vec::new()
        };
        crate::proto::MessagingStatus {
            state: overall.into(),
            name,
            connected_peers,
            error,
            mesh_state,
            listen,
            advertised_addrs,
            known_peers,
            relay_state,
            relay_url,
            relay_reason,
        }
    }

    pub async fn network_status(&self) -> crate::proto::NetworkStatusOk {
        let summary = self.messaging_status();
        // The directory as `directory()` builds it, with the mesh routes kept:
        // a remote session no mesh link carries is one the relay listed.
        let (mut rows, mesh_routes) = self.directory_with_routes().await;
        relay_link::merge(self, &mut rows);
        let book = mesh::peers::load_peers(&self.cfg.state_dir);
        let mesh_dir = self.cfg.state_dir.join("mesh");
        let (mesh_id_hex, device_fp, root_device_fp, is_root, cred_kind, not_after, renewal_due, lan_discovery, peers_live, paused) = {
            let state = self.state.lock().unwrap();
            let mesh = &state.mesh;
            let loaded = mesh::identity::load_mesh(&mesh_dir);
            let (mid, dfp) = match &loaded {
                mesh::identity::MeshIdentity::Ready(l) => (
                    mesh::identity::fingerprint(&l.root_spki),
                    mesh::identity::fingerprint(l.device.spki()),
                ),
                _ => (String::new(), String::new()),
            };
            let root_fp = match &loaded {
                mesh::identity::MeshIdentity::Ready(_) if mesh.is_root => dfp.clone(),
                mesh::identity::MeshIdentity::Ready(l) => mesh
                    .known_root(&l.root_spki, &dfp, self.clock.now_ms())
                    .map_or_else(String::new, |root| root.device_fp),
                _ => String::new(),
            };
            (
                mid,
                dfp,
                root_fp,
                mesh.is_root,
                mesh.local_kind.clone().unwrap_or_default(),
                mesh.local_not_after,
                mesh.renewal_due_at,
                mesh.lan_discovery.clone(),
                mesh.peers.clone(),
                mesh.paused.clone(),
            )
        };
        let mut remote_counts: HashMap<String, usize> = HashMap::new();
        let mut remote_sessions = Vec::new();
        for row in &rows {
            let machine_id = str_field(row, "machine_id");
            if machine_id.is_empty() || machine_id == self.machine {
                continue;
            }
            let machine_name = str_field(row, "machine_name");
            let route = (str_field(row, "id").to_string(), machine_id.to_string());
            let via = if mesh_routes.contains_key(&route) {
                "mesh"
            } else {
                "relay"
            };
            *remote_counts.entry(machine_name.to_string()).or_default() += 1;
            remote_sessions.push(crate::proto::RemoteSessionStatus {
                id: str_field(row, "id").to_string(),
                name: str_field(row, "name").to_string(),
                harness: str_field(row, "harness").to_string(),
                machine_id: machine_id.to_string(),
                machine_name: machine_name.to_string(),
                status: str_field(row, "status").to_string(),
                cwd: str_field(row, "cwd").to_string(),
                via: via.into(),
            });
        }
        let mut peers = Vec::new();
        for p in &peers_live {
            let recorded = book.record_for(&p.fingerprint, &p.address);
            let all_addrs = recorded
                .map(|r| {
                    r.addresses
                        .iter()
                        .map(|a| crate::proto::PeerAddrInfo {
                            addr: a.addr.clone(),
                            source: a.source.clone(),
                            last_seen_ms: a.last_seen_ms,
                        })
                        .collect()
                })
                .unwrap_or_default();
            let source = recorded
                .and_then(|r| r.addresses.iter().find(|a| a.addr == p.address).map(|a| a.source.clone()))
                .unwrap_or_else(|| if p.configured { "config".into() } else { String::new() });
            let last_seen_ms = recorded.and_then(|r| {
                r.last_connected_ms.or_else(|| r.addresses.first().map(|a| a.last_seen_ms))
            });
            // An address that has not answered carries the name the peer
            // book has for the device it lists the address for. The device
            // may have been renamed since: its own rows say what it is
            // called now.
            let renamed = recorded
                .filter(|r| p.fingerprint.is_empty() && !p.name.is_empty() && !r.fingerprint.is_empty())
                .and_then(|r| {
                    let of_device = |row: &&mesh::transport::PeerLive| {
                        !row.name.is_empty() && row.fingerprint.eq_ignore_ascii_case(&r.fingerprint)
                    };
                    peers_live.iter().find(of_device)
                });
            let name = renamed.map_or(&p.name, |row| &row.name);
            let remote_count = if name.is_empty() {
                0
            } else {
                remote_counts.get(name).copied().unwrap_or(0)
            };
            let paused = paused.contains(&p.address) || paused.contains(&p.fingerprint);
            // What a dialer last wrote no longer holds for a row it left.
            let waits = paused && !matches!(p.state.as_str(), "self" | "standby") && !p.state.starts_with("connected");
            let (state, reason, retry_at_ms) = if waits {
                ("paused".to_string(), String::new(), None)
            } else {
                (p.state.clone(), p.reason.clone(), p.retry_at_ms)
            };
            peers.push(crate::proto::PeerDetailStatus {
                name: name.clone(),
                fingerprint: p.fingerprint.clone(),
                address: p.address.clone(),
                all_addrs,
                source,
                state,
                reason,
                pinned: p.pinned,
                configured: p.configured,
                last_seen_ms,
                retry_at_ms,
                remote_sessions: remote_count,
                tls_kx: p.tls_kx.clone(),
                rtt_ms: p.rtt_ms,
                wire: p.wire,
                // Only the record of the linked device itself knows this.
                remote_ip: recorded
                    .filter(|r| p.state.starts_with("connected") && r.fingerprint.eq_ignore_ascii_case(&p.fingerprint))
                    .and_then(|r| r.last_ip.clone())
                    .unwrap_or_default(),
                paused,
            });
        }
        let relay = match &self.cfg.relay {
            Some(config::RelaySection::Valid(r)) => {
                let rs = self.state.lock().unwrap().incoming.replay.relay_status.clone();
                Some(crate::proto::RelayDetailStatus {
                    url: r.url().to_string(),
                    pin: r.key().to_string(),
                    state: summary.relay_state.clone(),
                    reason: summary.relay_reason.clone(),
                    retry_at_ms: rs.retry_at,
                    tls_kx: rs.tls_kx,
                    rtt_ms: rs.rtt_ms,
                    transport: rs.transport,
                })
            }
            Some(config::RelaySection::Invalid(_)) => Some(crate::proto::RelayDetailStatus {
                url: String::new(),
                pin: String::new(),
                state: "disabled".into(),
                reason: summary.relay_reason.clone(),
                retry_at_ms: None,
                tls_kx: String::new(),
                rtt_ms: None,
                transport: String::new(),
            }),
            None => None,
        };
        crate::proto::NetworkStatusOk {
            // The bridge is running: this is its own report.
            enabled: true,
            state: summary.state.clone(),
            local_only: self.cfg.local_only,
            name: summary.name.clone(),
            machine: self.machine.clone(),
            error: summary.error.clone(),
            mesh: Some(crate::proto::MeshDetailStatus {
                state: summary.mesh_state.clone(),
                reason: {
                    let reason = self.state.lock().unwrap().mesh.reason.clone();
                    if local_by_default(&self.cfg, &reason) { String::new() } else { reason }
                },
                mesh_id: mesh_id_hex,
                device_fp,
                root_device_fp,
                is_root,
                credential_kind: cred_kind,
                credential_not_after_ms: not_after,
                renewal_due_at_ms: renewal_due,
                listen: summary.listen.clone(),
                advertised_addrs: summary.advertised_addrs.clone(),
                lan_discovery,
            }),
            relay,
            peers,
            remote_sessions,
        }
    }
    /// Skip the current mesh dial backoff and attempt configured peers now.
    pub fn mesh_is_inactive(&self) -> bool {
        self.state.lock().unwrap().mesh.state != "active" && self.cfg.relay.is_none()
    }

    pub fn mesh_reconnect_now(&self) {
        self.reconnect(false)
    }

    /// This machine slept, or stalled as long: dial what is down now, and ask
    /// over each link that looks up whether it still is.
    pub(crate) fn woke(&self) {
        self.reconnect(true)
    }

    /// A tick that comes far later than it was due, by the time of day, says
    /// that the machine slept: monotonic timers stand still meanwhile.
    async fn watch_for_wake(self: Arc<Self>) {
        const TICK: Duration = Duration::from_secs(1);
        const LATE_MS: u64 = 5_000;
        let mut stop = self.stop.subscribe();
        let mut closing = self.closing.subscribe();
        while !*stop.borrow() && !*closing.borrow() {
            let before = self.clock.now_ms();
            tokio::select! {
                _ = stop.changed() => {}
                _ = closing.changed() => {}
                _ = self.clock.sleep("intercom-wake", TICK) => {
                    let took = self.clock.now_ms().saturating_sub(before);
                    if took > TICK.as_millis() as u64 + LATE_MS {
                        self.woke();
                    }
                }
            }
        }
    }

    fn reconnect(&self, woke: bool) {
        let (wake, peers_wake) = {
            let mut state = self.state.lock().unwrap();
            state.mesh.wake_epoch = state.mesh.wake_epoch.wrapping_add(woke.into());
            state.mesh.reconnect_epoch = state.mesh.reconnect_epoch.wrapping_add(1);
            (state.mesh.wake.clone(), state.mesh.peers_wake.clone())
        };
        peers_wake.notify_one();
        wake.notify_waiters();
    }

    /// Stop, resume or hurry the dialling of the device `fp`, or of `address`
    /// when no device is known there.
    pub async fn mesh_peer(
        &self,
        action: crate::proto::MeshPeerAction,
        fp: String,
        address: String,
    ) -> Result<(), String> {
        let paused = action == crate::proto::MeshPeerAction::Pause;
        let (state_dir, now) = (self.cfg.state_dir.clone(), self.clock.now_ms());
        let key = if fp.is_empty() { address.clone() } else { fp.clone() };
        tokio::task::spawn_blocking(move || mesh::peers::set_paused(&state_dir, &fp, &address, paused, now))
            .await
            .map_err(|error| error.to_string())??;
        let peers_wake = {
            let mut state = self.state.lock().unwrap();
            if !paused {
                state.mesh.redial.insert(key);
            }
            state.mesh.peers_wake.clone()
        };
        peers_wake.notify_one();
        Ok(())
    }

    pub async fn mesh_transfer_root(self: &Arc<Self>, target: &str) -> Result<(String, String), String> {
        mesh::transport::transfer_root(self, target).await
    }
    /// Stop admitting work and settle idle watches as `unavailable` while
    /// the native bridges and the watching processes are still alive; only
    /// then stop the bridges.
    pub async fn drain(&self) {
        self.closing.send_replace(true);
        // Queued messages were answered `accepted`: say what became of them
        // while the links are still up to carry that.
        let lanes = self.state.lock().unwrap().incoming.replay.lanes.upgrade();
        if lanes.is_some_and(|lanes| lanes.abandon_queued() > 0) {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        self.finish_idle("unavailable").await;
        self.native.stop_accepting();
    }
}
pub async fn start(mut cfg: Config, clock: crate::clock::Clock) -> Result<Running, String> {
    cfg.validate()?;
    // One bridge per user on the default socket: while another home's daemon
    // answers there, this home starts none and writes nothing.
    let shared_sock = cfg.sock == Config::default().sock;
    if shared_sock && localrpc::answers(&cfg.sock).await {
        return Err(BRIDGE_ELSEWHERE.into());
    }
    let config = cfg.clone();
    let mesh_snapshot = mesh::transport::load_snapshot(&cfg);
    // The state directory holds the MCP token and the mesh keys. It is made
    // owner-only here, before anything is written below it: the mesh
    // commands create a missing parent with the process umask.
    config::private_dir(&cfg.state_dir)?;
    let mut mcp_token_error = None;
    if !cfg.mcp_listen.is_empty() && cfg.mcp_token.trim().is_empty() {
        match config::generated_mcp_token(&cfg.state_dir) {
            Ok(token) => cfg.mcp_token = token,
            Err(error) => mcp_token_error = Some(format!("MCP token: {error}")),
        }
    }
    let mcp_status = match mcp_token_error {
        Some(error) => format!("error: {error}"),
        None => "disabled".into(),
    };
    let leftover = cfg.leftover_relay_keys();
    if !leftover.is_empty() {
        eprintln!(
            "intercom: leftover relay settings ignored: {}",
            leftover.join(", ")
        );
    }
    if cfg.leftover_enabled() {
        eprintln!("intercom: messaging.enabled ignored: messaging is always on");
    }
    if cfg.leftover_event_log_size() {
        eprintln!("intercom: messaging.eventLogSize ignored: the bridge keeps no event log");
    }
    let host = config::hostname();
    let name = if cfg.name.is_empty() {
        std::env::var("USER").unwrap_or_else(|_| "user".into())
    } else {
        cfg.name.clone()
    };
    let (stop, _) = watch::channel(false);
    let (closing, _) = watch::channel(false);
    let runtime = Arc::new(Runtime {
        persistence: Default::default(),
        cfg,
        clock,
        machine: format!("{name}@{host}"),
        stop,
        closing,
        rpc_tasks: Mutex::new(Vec::new()),
        native: native::Native::new(),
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
            incoming: deliveries::InjectionDedup::from_carried(std::mem::take(
                &mut *CARRIED_DEDUP.lock().unwrap(),
            )),
            subscriptions: HashMap::new(),
            idle_stable: HashMap::new(),
            next_epoch: 0,
            next_conn: 0,
            links: Default::default(),
            aliases: HashMap::new(),
            mcp_status,
            native_status: "starting".into(),
            mesh: Default::default(),
        }),
    });
    let (listener, socket_identity) = localrpc::bind(&runtime.cfg.sock).await.map_err(|error| {
        // Another home took the socket since the check above.
        if shared_sock && error == localrpc::IN_USE { BRIDGE_ELSEWHERE.to_string() } else { error }
    })?;
    let rt = runtime.clone();
    let mut tasks = vec![tokio::spawn(async move {
        localrpc::serve(rt, listener).await;
    })];
    let rt = runtime.clone();
    tasks.push(tokio::spawn(async move {
        rt.maintenance().await;
    }));
    let rt = runtime.clone();
    tasks.push(tokio::spawn(async move {
        rt.collect_ingress_periodically().await;
    }));
    let rt = runtime.clone();
    tasks.push(tokio::spawn(async move {
        let mut stop = rt.stop.subscribe();
        let mut closing = rt.closing.subscribe();
        tokio::select! {
            _ = stop.changed() => {},
            _ = closing.changed() => {},
            _ = rt.tool_status.get_or_init(probe_tool_status) => {},
        }
    }));
    let mut running = Running {
        runtime: runtime.clone(),
        tasks,
        #[cfg(unix)]
        socket_identity,
        supervision: None,
        config,
    };
    match native::start(&runtime).await {
        Ok(()) => runtime.state.lock().unwrap().native_status = "running".into(),
        Err(error) => {
            runtime.state.lock().unwrap().native_status = format!("degraded: {error}");
            eprintln!("intercom native: {error}");
        }
    }
    {
        let mut state = runtime.state.lock().unwrap();
        state.mesh.stamp = mesh_snapshot.stamp.clone();
        state.mesh.local_not_after = mesh_snapshot.not_after;
        if runtime.cfg.local_only {
            state.mesh.state = "inactive".into();
            state.mesh.reason = "local_only".into();
        } else if mesh_snapshot.local.is_none() {
            state.mesh.state = "inactive".into();
            state.mesh.reason = mesh_snapshot.reason.into();
        }
    }
    if !runtime.cfg.local_only {
        running.tasks.push(tokio::spawn(runtime.clone().watch_for_wake()));
        let rt = runtime.clone();
        running.tasks.push(tokio::spawn(async move {
            mesh::transport::supervise(rt).await;
        }));
    }
    if let Some(task) = relay_link::start(&runtime) {
        running.tasks.push(task);
    }
    Ok(running)
}
impl Runtime {
    pub fn mesh_directory_stamp(&self) -> mesh::identity::MeshStamp {
        self.state.lock().unwrap().mesh.stamp.clone()
    }
    pub fn mesh_identity_changed(&self, state_dir: &std::path::Path) -> bool {
        let gate = self.state.lock().unwrap().mesh.identity_gate.clone();
        let _gate = gate.lock().unwrap();
        self.state.lock().unwrap().mesh.stamp
            != mesh::identity::mesh_stamp(state_dir)
    }
    fn generated_mcp_token_file(&self) -> String {
        let path = self.cfg.state_dir.join(config::MCP_TOKEN_FILE);
        match std::fs::read_to_string(&path) {
            Ok(token) if token.trim() == self.cfg.mcp_token => path.to_string_lossy().into_owned(),
            _ => String::new(),
        }
    }
    async fn directory_with_routes(&self) -> (Vec<Value>, HashMap<(String, String), link::LinkId>) {
        self.directory_for_machine(None).await
    }
    async fn directory_for_machine(
        &self,
        machine: Option<&str>,
    ) -> (Vec<Value>, HashMap<(String, String), link::LinkId>) {
        let (mut rows, routed): (Vec<Value>, Vec<(link::LinkId, Value)>) = {
            let s = self.state.lock().unwrap();
            (
                s.sessions.values().map(|s| s.value.clone()).collect(),
                s.links.routed_directory_rows(),
            )
        };
        let mut candidate_routes = HashMap::new();
        let mut remote = Vec::with_capacity(routed.len());
        for (link_id, row) in routed {
            if plaintext_target(&row)
                && row["endpoint_expires_at_ms"]
                    .as_u64()
                    .is_none_or(|end| self.clock.now_ms() >= end)
            {
                continue;
            }
            candidate_routes
                .entry((
                    str_field(&row, "id").to_string(),
                    str_field(&row, "machine_id").to_string(),
                ))
                .or_insert(link_id);
            remote.push(row);
        }
        rows.extend(self.native.list().await);
        herdr::overlay(self, &mut rows).await;
        for ep in &self.cfg.endpoints {
            let id = format!("webhook/{}",ep.name);
            if endpoints::local(&self.cfg, &id).is_some() {
                rows.push(json!({"id":id,"name":ep.name,"harness":"webhook","status":"idle","cwd":"","plaintext":true}));
            }
        }
        if let Some(machine) = machine {
            // Scope before the merge: a local ID can shadow a peer's row in
            // the ordinary directory, but not in that peer's namespace.
            if machine == self.machine {
                remote.clear();
            } else {
                rows.clear();
                remote.retain(|row| str_field(row, "machine_id") == machine);
            }
        }
        merge_remote(&mut rows, remote, &self.machine);
        let s = self.state.lock().unwrap();
        for row in &mut rows {
            if let Some(name) = s.aliases.get(str_field(row, "id")) {
                row["name"] = json!(name);
            }
        }
        rows.sort_by(|a, b| {
            str_field(a, "id")
                .cmp(str_field(b, "id"))
                .then_with(|| str_field(a, "machine_id").cmp(str_field(b, "machine_id")))
        });
        rows.dedup_by(|a, b| {
            a["id"] == b["id"] && str_field(a, "machine_id") == str_field(b, "machine_id")
        });
        let routes = accepted_routes(&rows, &candidate_routes, &self.machine);
        (rows, routes)
    }
    pub async fn directory(&self) -> Vec<Value> {
        let mut rows = self.directory_with_routes().await.0;
        relay_link::merge(self, &mut rows);
        rows
    }
    /// The machines a command can name besides the owners of listed
    /// sessions: this one (`local`, and `label`, its device name in the mesh,
    /// empty outside one) and every mesh peer the daemon can route to,
    /// whether or not it has sessions.
    pub(super) fn machines(&self) -> Value {
        let state = self.state.lock().unwrap();
        let peers: Vec<Value> = state
            .links
            .mesh_identity_rows()
            .into_iter()
            .filter_map(|(id, _, fingerprint)| {
                let label = &state.links.try_get(id)?.mesh_label;
                (!label.is_empty()).then(|| json!({"label":label,"fingerprint":fingerprint}))
            })
            .collect();
        json!({"local":self.machine,"label":state.mesh.local_label(),"peers":peers})
    }
    pub fn local_agent(&self, row: &Value) -> bool {
        (str_field(row, "machine_id").is_empty() || str_field(row, "machine_id") == self.machine)
            && row["all"] != true
            && ["pi", "claude", "codex"].contains(&str_field(row, "harness"))
    }
    pub(in crate::intercom) async fn resolve_with_link(&self, to: &str) -> Result<(Value, Option<link::LinkId>), String> {
        if let Some((id, label)) = split_id_label(to) {
            return self.resolve_id_at_label(id, label).await;
        }
        self.resolve_directory_target(to, None).await
    }
    async fn resolve_directory_target(
        &self,
        to: &str,
        machine: Option<&str>,
    ) -> Result<(Value, Option<link::LinkId>), String> {
        let (rows, routes) = self.directory_for_machine(machine).await;
        let matches: Vec<_> = rows
            .iter()
            .filter(|v| str_field(v, "id") == to
                && (!plaintext_target(v) || !remote_target(v, &self.machine)))
            .cloned()
            .collect();
        let row = match matches.len() {
            1 => matches[0].clone(),
            n if n > 1 => {
                let local_hits: Vec<_> = matches
                    .iter()
                    .filter(|row| !remote_target(row, &self.machine))
                    .cloned()
                    .collect();
                if local_hits.len() == 1 {
                    local_hits[0].clone()
                } else {
                    let labels: Vec<_> = matches
                        .iter()
                        .map(|v| str_field(v, "machine_id").to_string())
                        .collect();
                    return Err(format!("ambiguous session {to:?}: {labels:?}"));
                }
            }
            _ => {
                let query = to.to_lowercase();
                let matches: Vec<_> = rows
                    .into_iter()
                    .filter(|row| {
                        !plaintext_target(row)
                            && str_field(row, "name").to_lowercase().contains(&query)
                    })
                    .collect();
                match matches.len() {
                    1 => matches[0].clone(),
                    0 => return Err(format!("unknown session {to:?}")),
                    _ => return Err(format!("ambiguous session name {to:?}")),
                }
            }
        };
        let link_id = routes
            .get(&(
                str_field(&row, "id").to_string(),
                str_field(&row, "machine_id").to_string(),
            ))
            .copied();
        Ok((row, link_id))
    }

    async fn resolve_id_at_label(
        &self,
        id: &str,
        label: &str,
    ) -> Result<(Value, Option<link::LinkId>), String> {
        // A device-qualified reply must never fall through to a peer that
        // happens to advertise the fingerprint as a display label, even
        // when the relay is disconnected.
        if !id.starts_with("webhook/") && crate::relay::manifest::fingerprint(label) {
            let state = self.state.lock().unwrap();
            return state.links.routed_directory_rows().into_iter().find_map(|(link, row)| {
                (str_field(&row, "id") == id
                    && state.links.try_get(link).is_some_and(|peer| peer.mesh_fingerprint == label))
                    .then_some((row, Some(link)))
            }).ok_or_else(|| format!("unknown session {id}@{label}"));
        }
        let (rows, routes) = self.directory_with_routes().await;
        let matches: Vec<_> = rows
            .iter()
            .filter(|v| str_field(v, "id") == id && (str_field(v, "machine_id") == label
                || (id.starts_with("webhook/") && str_field(v, "owner_device") == label)))
            .cloned()
            .collect();
        if matches.len() > 1 {
            return Err(format!("ambiguous session {id}@{label}"));
        }
        if let Some(row) = matches.into_iter().next() {
            let link_id = routes
                .get(&(id.to_string(), str_field(&row, "machine_id").to_owned()))
                .copied();
            return Ok((row, link_id));
        }
        if id.starts_with("webhook/") {
            if label == self.machine && endpoints::local(&self.cfg, id).is_some() {
                return Ok((json!({"id":id,"harness":"webhook","plaintext":true}), None));
            }
            return Err(format!("unknown endpoint {id}@{label}"));
        }
        let state = self.state.lock().unwrap();
        match state.links.mesh_for_label(label) {
            Err(candidates) => Err(format!(
                "ambiguous machine {label:?}: candidates {candidates:?}"
            )),
            Ok(None) => Err(format!("unknown session {id}@{label}")),
            Ok(Some(link_id)) => {
                let Some(link) = state.links.try_get(link_id) else {
                    return Err(format!("unknown session {id}@{label}"));
                };
                if link.connection.writer.is_some() {
                    return Err(format!("unknown session {id}@{label}"));
                }
                Ok((
                    json!({ "id": id, "machine_id": label, "harness": "pi" }),
                    Some(link_id),
                ))
            }
        }
    }
    pub async fn resolve(&self, to: &str) -> Result<Value, String> {
        self.resolve_with_link(to).await.map(|(row, _)| row)
    }
    pub async fn push(&self, target: &str, value: Value) -> Result<(), String> {
        self.push_with_outcome(target, value).await.map_err(|(_, error)| error)
    }

    // An enqueue failure proves no write; once dequeued, even a writer's
    // error may follow a partial write. Do not infer proof from error text.
    async fn push_with_outcome(&self, target: &str, value: Value) -> Result<(), (bool, String)> {
        let tx = self
            .state
            .lock()
            .unwrap()
            .sessions
            .get(target)
            .map(|s| s.tx.clone())
            .ok_or_else(|| (false, "session unavailable".to_string()))?;
        let (written, rx) = oneshot::channel();
        tokio::time::timeout(
            Duration::from_secs(5),
            tx.send(Push {
                value,
                written: Some(written),
                fence: None,
            }),
        )
        .await
        .map_err(|_| (false, "plugin write timeout".to_string()))?
        .map_err(|_| (false, "plugin disconnected".to_string()))?;
        tokio::select! {
            biased;
            result = rx => result.unwrap_or_else(|_| Err("plugin write outcome unknown".into())).map_err(|error| (true, error)),
            _ = self.clock.sleep("intercom-write-ack", Duration::from_secs(5)) => {
                Err((true, "plugin write outcome unknown".into()))
            }
        }
    }
    pub async fn send(
        &self,
        from: &str,
        to: &str,
        body: &str,
        reply: &str,
        mode: &str,
    ) -> Result<Value, String> {
        let origin = if from.is_empty() { reply } else { from };
        if origin.starts_with("webhook/") {
            return Err("endpoint source requires authenticated endpoint ingress".into());
        }
        if let Some(result) = relay_link::send(self, origin, to, body, mode).await {
            return result;
        }
        let (target, target_link) = self.resolve_with_link(to).await?;
        self.send_resolved(
            origin,
            target,
            target_link,
            body,
            mode,
            &uuid::Uuid::new_v4().to_string(),
            None,
            None,
        )
        .await
    }
    pub async fn native_inbound(
        &self,
        source: Value,
        target: Value,
        reply_endpoint: Value,
        native_mid: &str,
        body: &str,
        mode: &str,
    ) -> Result<Value, String> {
        self.native.validate_source(&source)?;
        if native_mid.is_empty() {
            return Err("native message ID is empty".into());
        }
        let origin = str_field(&source, "id");
        let to = str_field(&target, "id").to_string();
        let remote = remote_target(&target, &self.machine);
        let mid = if remote {
            uuid::Uuid::new_v4().to_string()
        } else {
            native_mid.to_string()
        };
        let guard = self.native.route_guard(&reply_endpoint).await?;
        let target_link = self.native.target_link(&target);
        let result = self
            .send_resolved(
                origin,
                target,
                target_link,
                body,
                mode,
                &mid,
                Some((&source, &reply_endpoint, native_mid)),
                Some(guard),
            )
            .await;
        if let Ok(response) = &result {
            if !remote {
                let status = str_field(response, "status");
                if let Err(error) = self
                    .native
                    .receipt(
                        origin,
                        Some(&source),
                        Some(&reply_endpoint),
                        &to,
                        native_mid,
                        status,
                        "",
                    )
                    .await
                {
                    eprintln!(
                        "intercom native: {status} receipt for {native_mid} not returned to {origin}: {error}"
                    );
                }
            }
        }
        if let Err(error) = &result {
            let status = if remote
                && (error.contains("refuse")
                    || error.contains("isolatePeerMachines")
                    || error.contains("settings")
                    || error.contains("remote source"))
            {
                "refused"
            } else {
                "dropped"
            };
            if let Err(callback) = self
                .native
                .receipt(
                    origin,
                    Some(&source),
                    Some(&reply_endpoint),
                    &to,
                    native_mid,
                    status,
                    "",
                )
                .await
            {
                eprintln!(
                    "intercom native: {status} receipt for {native_mid} not returned to {origin}: {callback}"
                );
            }
        }
        result
    }
    #[allow(clippy::too_many_arguments)] // Preserve the explicit send admission and write fence.
    async fn send_resolved(
        &self,
        origin: &str,
        target: Value,
        target_link: Option<link::LinkId>,
        body: &str,
        mode: &str,
        mid: &str,
        native: Option<(&Value, &Value, &str)>,
        fence: Option<tokio::sync::OwnedMutexGuard<()>>,
    ) -> Result<Value, String> {
        if *self.closing.borrow() {
            return Err("intercom is shutting down".into());
        }
        check_from_mode(mode)?;
        let to = str_field(&target, "id");
        let remote = remote_target(&target, &self.machine);
        if remote && self.cfg.remote_messages == "refuse" {
            return Err("cross-machine operation refused: remote_messages=refuse".into());
        }
        if remote && origin.starts_with("claude/") {
            self.native.check_remote_source(origin)?;
        }
        let origin_endpoint = native
            .map(|(source, _, _)| source.clone())
            .or_else(|| self.native.endpoint(origin));
        let reply_endpoint = match native {
            Some((_, reply, _)) => Some(reply.clone()),
            None if origin.starts_with("claude/") && !remote => self.native.reply_endpoint(to).ok(),
            _ => None,
        };
        let outbound_link = if remote {
            Some(target_link.ok_or("remote target has no link provenance")?)
        } else {
            None
        };
        {
            let mut state = self.state.lock().unwrap();
            state.prune_deliveries(self.clock.now_ms());
            state.admit(mid, origin, to, remote, self.clock.now_ms())?;
            if let Some(delivery) = state.messages.get_mut(mid) {
                if delivery
                    .outbound_link
                    .is_some_and(|existing| Some(existing) != outbound_link)
                {
                    return Err("delivery link identity conflict".into());
                }
                delivery.outbound_link = outbound_link;
                delivery.target_endpoint = Some(target.clone());
                delivery.origin_endpoint = origin_endpoint;
                delivery.reply_endpoint = reply_endpoint;
                if let Some((_, _, native_mid)) = native {
                    delivery.native_id = native_mid.to_string();
                }
            }
        }
        if let Some(link_id) = outbound_link {
            return engine::send_on(self, link_id, origin, to, body, mode, mid, fence).await;
        }
        let frame = json!({"type":"deliver","session_id":to,"from":origin,"body":body,"reply_to":origin,"message_id":mid});
        let result = if str_field(&target, "harness") == "webhook" {
            webhook::webhook(&self.cfg, to, origin, body, mid).await
        } else {
            self.inject_local(&target, frame, mode, native.is_some(), fence)
                .await
        };
        match result {
            Ok(status) => {
                self.initial_status(mid, &status);
                if status == "read" {
                    self.local_receipt(mid, to, "read").await;
                }
                let mut out = json!({"message_id":mid,"status":if status=="read"{"delivered"}else{&status}});
                if str_field(&target, "harness") == "webhook" {
                    out["last_hop"] = json!("unencrypted");
                }
                Ok(out)
            }
            Err(error) => {
                let status = if deliveries::outcome_unknown(&error) {
                    "unknown"
                } else {
                    "dropped"
                };
                self.record_status(mid, status, false);
                let mut output = json!({"message_id":mid,"status":status,"error":error});
                if str_field(&target, "harness") == "webhook" {
                    output["last_hop"] = json!(crate::relay::endpoint::LAST_HOP);
                }
                Ok(output)
            }
        }
    }
    async fn push_native_snapshot(
        &self,
        target: &Value,
        value: Value,
        fence: Option<tokio::sync::OwnedMutexGuard<()>>,
    ) -> Result<(), String> {
        let id = str_field(target, "id");
        let matches = |session: &Session| {
            target["_alias_owner"].as_u64() == Some(session.owner)
                && target["_alias_epoch"].as_u64() == Some(session.epoch)
        };
        let tx = {
            let state = self.state.lock().unwrap();
            state
                .sessions
                .get(id)
                .filter(|session| matches(session))
                .map(|session| session.tx.clone())
                .ok_or("native alias plugin generation changed")?
        };
        let permit = tokio::time::timeout(Duration::from_secs(5), tx.reserve_owned())
            .await
            .map_err(|_| "plugin write timeout".to_string())?
            .map_err(|_| "plugin disconnected".to_string())?;
        let (written, rx) = oneshot::channel();
        {
            let state = self.state.lock().unwrap();
            if *self.closing.borrow() || !state.sessions.get(id).is_some_and(matches) {
                return Err("native alias plugin generation changed".into());
            }
            permit.send(Push {
                value,
                written: Some(written),
                fence,
            });
        }
        tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .map_err(|_| "plugin write outcome unknown".to_string())?
            .map_err(|_| "plugin write outcome unknown".to_string())?
            .map_err(|error| format!("plugin write outcome unknown: {error}"))
    }
    fn initial_status(&self, mid: &str, status: &str) {
        self.record_status(
            mid,
            if status == "read" {
                "delivered"
            } else {
                status
            },
            false,
        );
    }
    fn record_status(&self, mid: &str, status: &str, relay: bool) {
        if let Err(error) =
            self.state
                .lock()
                .unwrap()
                .record_status(mid, status, relay, self.clock.now_ms())
        {
            eprintln!("intercom receipt {mid} not tracked: {error}");
        }
    }
    pub(super) async fn status_report(self: &Shared) -> Value {
        let mut report = self
            .tool_status
            .get_or_init(probe_tool_status)
            .await
            .clone();
        report["herdr_socket"] = json!(herdr::socket_path().to_string_lossy());
        match herdr::call("ping", json!({}), std::time::Duration::from_secs(2)).await {
            Ok(pong) => {
                report["herdr"] = pong["version"].clone();
                if pong["protocol"].as_u64().unwrap_or(0) > 0 {
                    report["herdr_protocol"] = pong["protocol"].clone();
                }
            }
            Err(_) => {
                report["herdr"] = json!(if str_field(&report, "herdr_path").is_empty() {
                    "not installed"
                } else {
                    "not running"
                });
            }
        }
        if str_field(&report, "codex_path").is_empty() {
            report["codex"] = json!("not installed");
        } else {
            report["codex_install"] = json!(codex_install(std::path::Path::new(str_field(
                &report,
                "codex_path"
            ))));
            report.as_object_mut().unwrap().extend(
                self.native
                    .codex_status()
                    .await
                    .as_object()
                    .unwrap()
                    .clone(),
            );
        }
        let rows = self.directory().await;
        let mut claude = 0;
        let mut pi = 0;
        let mut codex = 0;
        let mut panes = 0;
        for row in rows.iter().filter(|row| {
            let machine = str_field(row, "machine_id");
            (machine.is_empty() || machine == self.machine) && row["all"] != true
        }) {
            match str_field(row, "harness") {
                "claude" => claude += 1,
                "pi" => pi += 1,
                "codex" => codex += 1,
                _ => {}
            }
            if !str_field(row, "herdr_pane_id").is_empty() {
                panes += 1;
            }
        }
        let (mcp, native) = {
            let state = self.state.lock().unwrap();
            (state.mcp_status.clone(), state.native_status.clone())
        };
        let name = self.device_name();
        report.as_object_mut().unwrap().extend(json!({"machine":self.machine,"name":name,"daemon":"running","pid":std::process::id(),"daemon_version":crate::VERSION,"cwd":std::env::current_dir().map(|path|path.to_string_lossy().into_owned()).unwrap_or_default(),"socket":self.cfg.sock,"mcp_listen":self.cfg.mcp_listen,"mcp_status":mcp,"mcp_url":if mcp=="running"{self.mcp_url.lock().unwrap().clone()}else{String::new()},"mcp_token_file":if mcp=="running"{self.generated_mcp_token_file()}else{String::new()},"native_status":native,"supervised":self.state.lock().unwrap().supervised}).as_object().unwrap().clone());
        for (key, count) in [
            ("claude_n", claude),
            ("pi_n", pi),
            ("codex_n", codex),
            ("in_panes_n", panes),
        ] {
            if count > 0 {
                report[key] = json!(count);
            }
        }
        {
            let state = self.state.lock().unwrap();
            let ingress = &state.incoming.replay;
            if mesh::transport::mesh_configured(&self.cfg) || mesh::identity::has_mesh_identity(&self.cfg.state_dir) || ingress.unavailable || ingress.direct_only_fallback {
                report["mesh"] = state.mesh.report();
                if ingress.direct_only_fallback {
                    report["mesh"]["ingressError"] = json!("durable ingress unavailable; using direct-only dedup until restart");
                } else if ingress.unavailable {
                    report["mesh"]["ingressError"] = json!("durable ingress unavailable");
                }
            }
        }
        if self.cfg.relay.is_some() {
            report["relay"] = self.state.lock().unwrap().incoming.replay.relay_status.report();
        }
        if self.has_ingress_store() {
            let rt = self.clone();
            let jump = tokio::task::spawn_blocking(move || rt.ingress_forward_jump());
            if let Ok(Ok(Some(jump @ 1..))) =
                tokio::time::timeout(Duration::from_millis(100), jump).await
            {
                report["ingress_floor_forward_jump_ms"] = json!(jump);
            }
        }
        let leftover = self.cfg.leftover_relay_keys();
        if !leftover.is_empty() {
            report["legacyRelayIgnored"] = json!(leftover);
        }
        if self.cfg.leftover_enabled() {
            report["legacyEnabledIgnored"] = json!(true);
        }
        if self.cfg.leftover_event_log_size() {
            report["legacyEventLogSizeIgnored"] = json!(true);
        }
        report
    }
    pub async fn receipt(&self, mid: &str, reporter: &str, status: &str) {
        self.receipt_with_reason(mid, reporter, status, "").await;
    }
    pub(super) async fn receipt_with_reason(
        &self,
        mid: &str,
        reporter: &str,
        status: &str,
        reason: &str,
    ) {
        let reason = deliveries::normalize_drop_reason(reason);
        let delivery = {
            let mut s = self.state.lock().unwrap();
            s.prune_deliveries(self.clock.now_ms());
            let active = s.active(mid);
            if !active {
                return;
            }
            s.renew_history(mid, self.clock.now_ms());
            let Some(d) = s.messages.get_mut(mid) else {
                return;
            };
            if d.target != reporter || deliveries::rank(status) == 0 {
                return;
            }
            let rearm = active && d.route_terminal() && d.status != status;
            let ignored = d.ignores(status, false);
            if !rearm {
                d.consider(status, false, self.clock.now_ms());
            }
            if ignored && !rearm || d.status == "delivered" && !d.route_terminal() {
                return;
            }
            // A terminal forward (explicit or a maintenance retry) is already
            // in flight: it either commits the route or schedules a retry, so
            // a repeated status must not render the same receipt again.
            if d.route_terminal() && d.forwarding {
                return;
            }
            // Fence maintenance retries off while the first terminal forward is
            // in flight, and keep its reason for any genuine retry.
            d.drop_reason = reason.into();
            if d.route_terminal() {
                d.forwarding = true;
            }
            d.clone()
        };
        if delivery.route_terminal() {
            self.retry_receipt(mid, delivery).await;
        } else {
            self.forward_receipt(mid, delivery, reason).await;
        }
    }
    async fn forward_receipt(&self, mid: &str, delivery: Delivery, reason: &str) -> bool {
        let result = if let Some(link_id) = delivery.reply_link {
            let tx = self
                .state
                .lock()
                .unwrap()
                .links
                .try_get(link_id)
                .and_then(|link| link.connection.writer.clone());
            match tx {Some(tx)=>tx.send(json!({"type":"receipt","message_id":mid,"session_id":delivery.target,"from":delivery.target,"status":delivery.status}).into()).await.map_err(|_|"peer disconnected".to_string()),None=>Err("peer disconnected".into())}
        } else if delivery.origin.starts_with("claude/") {
            self.native
                .receipt(
                    &delivery.origin,
                    delivery.origin_endpoint.as_ref(),
                    delivery.reply_endpoint.as_ref(),
                    &delivery.target,
                    if delivery.native_id.is_empty() {
                        mid
                    } else {
                        &delivery.native_id
                    },
                    &delivery.status,
                    reason,
                )
                .await
        } else if delivery.origin.starts_with("codex/") {
            Ok(())
        } else {
            self.push(&delivery.origin,json!({"type":"receipt","from":delivery.target,"status":delivery.status,"message_id":mid})).await
        };
        if result.is_ok() && delivery.route_terminal() {
            self.state
                .lock()
                .unwrap()
                .commit_delivery(mid, &delivery.token);
        }
        result.is_ok()
    }
    async fn retry_receipt(&self, mid: &str, delivery: Delivery) {
        let mut forward = Forwarding {
            runtime: self,
            mid,
            token: delivery.token.clone(),
            forwarded: false,
        };
        forward.forwarded = self
            .forward_receipt(mid, delivery.clone(), &delivery.drop_reason)
            .await;
    }
}
/// Clears a delivery's in-flight forward even when the forwarding future is
/// cancelled, so maintenance can retry it.
struct Forwarding<'a> {
    runtime: &'a Runtime,
    mid: &'a str,
    token: Arc<()>,
    forwarded: bool,
}
impl Drop for Forwarding<'_> {
    fn drop(&mut self) {
        let mut state = self.runtime.state.lock().unwrap();
        if let Some(current) = state
            .messages
            .get_mut(self.mid)
            .filter(|current| Arc::ptr_eq(&current.token, &self.token))
        {
            current.forwarding = false;
            if !self.forwarded {
                current.retry_failed(self.runtime.clock.now_ms());
            }
        }
    }
}
fn split_id_label(to: &str) -> Option<(&str, &str)> {
    let (id, label) = to.rsplit_once('@')?;
    if id.is_empty() || label.is_empty() {
        return None;
    }
    Some((id, label))
}

fn remote_target(row: &Value, machine: &str) -> bool {
    let owner = str_field(row, "machine_id");
    !owner.is_empty() && owner != machine
}
/// Remote rows never shadow local sessions; remote routes require an owner.
fn accepted_routes(
    rows: &[Value],
    candidates: &HashMap<(String, String), link::LinkId>,
    machine: &str,
) -> HashMap<(String, String), link::LinkId> {
    rows.iter()
        .filter_map(|row| {
            if !remote_target(row, machine) {
                return None;
            }
            let key = (
                str_field(row, "id").to_string(),
                str_field(row, "machine_id").to_string(),
            );
            candidates.get(&key).copied().map(|link_id| (key, link_id))
        })
        .collect()
}
fn merge_remote(rows: &mut Vec<Value>, remote: Vec<Value>, machine: &str) {
    let local: HashSet<String> = rows
        .iter()
        .map(|r| str_field(r, "id").to_string())
        .collect();
    rows.extend(remote.into_iter().filter_map(|mut row| {
        let owner = str_field(&row, "machine_id");
        let id = str_field(&row, "id");
        let peer_webhook = crate::relay::endpoint::valid_id(id)
            && row["plaintext"] == true && str_field(&row, "harness") == "webhook";
        if owner.is_empty() || owner == machine || (local.contains(id) && !peer_webhook)
            || (plaintext_target(&row) && !peer_webhook) {
            return None;
        }
        row.as_object_mut()?.remove("_relay_endpoint");
        Some(row)
    }));
}
pub fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}
/// Plaintext endpoints require an explicit ID, not a human-readable name.
fn plaintext_target(row: &Value) -> bool {
    row["plaintext"] == true
        || str_field(row, "harness") == "webhook"
        || str_field(row, "id").starts_with("webhook/")
}

const FROM_MODES: [&str; 3] = ["", "prompting", "bypass"];
pub(in crate::intercom) fn check_from_mode(mode: &str) -> Result<(), String> {
    if FROM_MODES.contains(&mode) {
        Ok(())
    } else {
        Err("from_mode must be prompting or bypass".into())
    }
}
/// An intercom session id: `<kind>/<id>` where the id half follows the daemon
/// session-id grammar. Ids are interpolated into native envelopes and reply
/// instructions, so anything else is refused at trust boundaries.
pub(crate) fn valid_intercom_id(id: &str) -> bool {
    id.split_once('/').is_some_and(|(kind, rest)| {
        !kind.is_empty()
            && kind
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            && crate::daemon::valid_session_id(rest)
    })
}
/// The directory row as published beyond this daemon: `_`-prefixed fields are
/// internal routing state and the pid is only meaningful on this host.
pub(crate) fn public_row(mut row: Value) -> Value {
    if let Some(fields) = row.as_object_mut() {
        fields.retain(|key, _| !key.starts_with('_') && key != "pid");
    }
    row
}

/// Each tool's `(path, --version)` probe, run concurrently so a slow tool
/// costs one probe budget, not one per tool.
async fn tool_versions() -> [(&'static str, Option<(std::path::PathBuf, String)>); 4] {
    let (claude, pi, herdr, codex) = tokio::join!(
        tool_version("claude"),
        tool_version("pi"),
        tool_version("herdr"),
        tool_version("codex")
    );
    [
        ("claude", claude),
        ("pi", pi),
        ("herdr", herdr),
        ("codex", codex),
    ]
}

async fn probe_tool_status() -> Value {
    let mut report = json!({});
    for (tool, probe) in tool_versions().await {
        if let Some((path, version)) = probe {
            report[format!("{tool}_path")] = json!(path.to_string_lossy());
            if tool != "herdr" {
                report[tool] = json!(version);
            }
        }
    }
    report
}

fn codex_install(path: &std::path::Path) -> &'static str {
    let home = std::env::var_os("CODEX_HOME")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| config::home().join(".codex"));
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if resolved.to_string_lossy().contains(".app/")
        || resolved
            .to_string_lossy()
            .to_lowercase()
            .contains("codex.app")
    {
        "desktop"
    } else if home.join("packages/standalone/current/codex").exists() {
        "standalone"
    } else {
        "npm"
    }
}

pub(super) async fn tool_status_report() -> Value {
    let mut report = json!({"herdr_socket":herdr::socket_path().to_string_lossy()});
    let [claude, pi, herdr_probe, codex] = tool_versions().await;
    for (tool, probe) in [claude, pi, codex] {
        if let Some((path, version)) = probe {
            report[tool] = json!(version);
            report[format!("{tool}_path")] = json!(path.to_string_lossy());
            if tool == "codex" {
                let home = std::env::var_os("CODEX_HOME")
                    .filter(|value| !value.is_empty())
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| config::home().join(".codex"));
                let resolved = std::fs::canonicalize(&path).unwrap_or(path);
                let desktop = resolved.to_string_lossy().contains(".app/")
                    || resolved
                        .to_string_lossy()
                        .to_lowercase()
                        .contains("codex.app");
                report["codex_install"] = json!(if desktop {
                    "desktop"
                } else if home.join("packages/standalone/current/codex").exists() {
                    "standalone"
                } else {
                    "npm"
                });
                let socket = ["CODEX_APP_SERVER_SOCK", "CODEX_APP_SERVER_SOCKET"]
                    .into_iter()
                    .find_map(|key| {
                        std::env::var_os(key).and_then(|value| match value.to_str() {
                            Some(text) if text.trim().is_empty() => None,
                            Some(text) => Some(std::path::PathBuf::from(text.trim())),
                            None => Some(std::path::PathBuf::from(value)),
                        })
                    })
                    .unwrap_or_else(|| home.join("app-server-control/app-server-control.sock"));
                #[cfg(unix)]
                let reachable = matches!(
                    tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        tokio::net::UnixStream::connect(&socket)
                    )
                    .await,
                    Ok(Ok(_))
                );
                #[cfg(not(unix))]
                let reachable = false;
                report["codex_app_server"] = json!(if reachable {
                    format!("external listener ({})", socket.display())
                } else {
                    "not attached".into()
                });
            }
        }
    }
    if let Some((path, _)) = herdr_probe.1 {
        report["herdr_path"] = json!(path.to_string_lossy());
        match herdr::call("ping", json!({}), std::time::Duration::from_secs(2)).await {
            Ok(pong) => {
                report["herdr"] = pong["version"].clone();
                if pong["protocol"].as_u64().unwrap_or(0) > 0 {
                    report["herdr_protocol"] = pong["protocol"].clone();
                }
            }
            Err(_) => report["herdr"] = json!("not running"),
        }
    } else {
        report["herdr"] = json!("not installed");
    }
    report
}

/// A loaded machine can take seconds to answer `--version` (a real
/// `claude --version` took ~1.9s under test load), and the startup probe is
/// cached for the daemon's life, so a tight budget pins an empty version.
/// The probe never blocks startup, and probes run concurrently, so this
/// bounds only how long the first status waits on a hung tool.
const TOOL_VERSION_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

async fn tool_version(name: &str) -> Option<(std::path::PathBuf, String)> {
    for directory in std::env::split_paths(&std::env::var_os("PATH")?) {
        let path = directory.join(name);
        if !path.is_file() {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let cpath = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
            if unsafe { libc::access(cpath.as_ptr(), libc::X_OK) } != 0 {
                continue;
            }
        }
        if !path.is_absolute() {
            return None;
        }
        #[cfg(unix)]
        let mut command = {
            let mut command = crate::sys::command_tokio("/bin/sh");
            command
                .arg("-c")
                .arg("exec \"$1\" --version 2>&1")
                .arg("pi-famulus-tool-version")
                .arg(&path);
            command
        };
        #[cfg(not(unix))]
        let mut command = {
            let mut command = crate::sys::command_tokio(&path);
            command.arg("--version");
            command
        };
        command
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        let version = match tokio::time::timeout(TOOL_VERSION_BUDGET, command.output()).await {
            Ok(Ok(output)) => String::from_utf8_lossy(&output.stdout)
                .trim()
                .lines()
                .next()
                .unwrap_or("")
                .to_string(),
            _ => String::new(),
        };
        return Some((path, version));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discarded_remote_collision_cannot_stamp_a_route_on_a_local_row() {
        let rows = vec![json!({"id":"pi/local","machine_id":""})];
        let candidates =
            HashMap::from([(("pi/local".into(), String::new()), link::LinkId::Synthetic)]);
        assert!(
            accepted_routes(&rows, &candidates, "local-host").is_empty(),
            "discarded remote collision stamped a route on a local row"
        );

        let hosted = vec![json!({
            "id":"webhook/hosted",
            "machine_id":"",
            "harness":"webhook",
            "_relay_endpoint":true
        })];
        let hosted_candidates = HashMap::from([(
            ("webhook/hosted".into(), String::new()),
            link::LinkId::Synthetic,
        )]);
        assert!(accepted_routes(&hosted, &hosted_candidates, "local-host").is_empty());
    }

    /// The tool probe and the Herdr endpoint resolve inside the test
    /// environment (hermetic.rs): no host tool is found, so none runs, and
    /// Herdr is looked for under the test's own HOME.
    #[cfg(unix)]
    #[tokio::test]
    async fn tool_probe_and_herdr_socket_stay_inside_the_test_environment() {
        for (tool, probe) in tool_versions().await {
            assert!(probe.is_none(), "the probe found host {tool}: {probe:?}");
        }
        let socket = herdr::socket_path();
        assert!(socket.starts_with(config::home()), "{}", socket.display());
        assert!(!socket.exists(), "{}", socket.display());
    }

    #[cfg(unix)] // The local intercom listener is Unix-only.
    #[tokio::test]
    async fn relay_config_stays_disabled_without_blocking_local_startup() {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

        let id = uuid::Uuid::new_v4().simple().to_string();
        let root = std::env::temp_dir().join(format!("rc-{}", &id[..8]));
        let socket_dir = root.join("run");
        for directory in [&root, &socket_dir] {
            let mut builder = std::fs::DirBuilder::new();
            builder.mode(0o700).create(directory).unwrap();
            assert_eq!(
                directory.metadata().unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        let socket = socket_dir.join("bridge.sock");
        let dial_probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("wss://{}/relay/v1", dial_probe.local_addr().unwrap());
        let key = "a".repeat(64);
        for (relay, reason) in [
            (json!({"url":url,"key":key}), "mesh identity missing"),
            (json!({"url":url}), "InvalidRelayConfig"),
            (json!({"url":url,"key":key,"kee":key}), "InvalidRelayConfig"),
            (json!({"url":url,"key":12}), "InvalidRelayConfig"),
            (json!({"url":"ws://127.0.0.1/relay/v1","key":key}), "InvalidRelayConfig"),
            (json!({"url":url,"key":"bad-pin"}), "InvalidRelayConfig"),
            (json!([url, key]), "InvalidRelayConfig"),
        ] {
            std::fs::write(root.join("config.json"), json!({"messaging":{
                "relay":relay, "sock":socket
            }}).to_string()).unwrap();
            let cfg = Config::load(&root, &cli::Options::without_overrides()).unwrap();
            let running = tokio::time::timeout(Duration::from_secs(2), start(cfg, crate::clock::Clock::default()))
                .await.expect("local startup waited for the relay").unwrap();
            // The valid-config supervisor is asynchronous. Wait on its own
            // state without repeatedly invoking the tool and Herdr probes.
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let relay = running.runtime.state.lock().unwrap().incoming.replay.relay_status.report();
                    if relay["status"] == "disabled" {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.expect("relay did not report its local configuration failure");
            let status = running.runtime.status_report().await;
            assert!(running.runtime.cfg.sock.exists(), "local listener did not bind");
            assert_eq!(status["daemon"], "running");
            assert_eq!(status["relay"]["status"], "disabled");
            assert!(status["relay"]["reason"].as_str().unwrap().starts_with(reason));
            tokio::time::timeout(Duration::from_secs(2), running.shutdown())
                .await
                .expect("local shutdown must not depend on spawned tasks being polled before it");
        }
        assert!(tokio::time::timeout(std::time::Duration::from_millis(30), dial_probe.accept()).await.is_err());
        assert!(serde_json::from_value::<Config>(json!({"enabled": "not-a-bool"})).is_err());
        assert!(serde_json::from_value::<Config>(json!({"mesh": {"typo":1}})).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_default_config_carries_no_enabled_key() {
        let def = Config::default();
        assert!(!def.leftover_enabled());
        let cfg = serde_json::to_value(&def).unwrap();
        assert!(cfg.get("enabled").is_none());
    }

    #[test]
    fn only_a_missing_identity_without_a_relay_or_peers_is_local_by_default() {
        let plain = Config::default();
        let with_relay: Config = serde_json::from_value(json!({
            "relay": {"url": "wss://relay.example/relay/v1", "key": "ab".repeat(32)}
        }))
        .unwrap();
        let with_peers: Config = serde_json::from_value(json!({
            "mesh": {"peers": [{"address": "192.0.2.1:7447"}]}
        }))
        .unwrap();
        // A mesh section that names no peer only tunes the defaults.
        let mesh_without_peers: Config = serde_json::from_value(json!({
            "mesh": {"listen": "127.0.0.1:0", "lanDiscovery": false, "peers": []}
        }))
        .unwrap();
        let local_only = Config { local_only: true, ..Config::default() };
        assert!(local_by_default(&plain, "absent"));
        assert!(local_by_default(&mesh_without_peers, "absent"));
        // The relay needs the credential, and so does dialling a peer.
        assert!(!local_by_default(&with_relay, "absent"));
        assert!(!local_by_default(&with_peers, "absent"));
        // An identity that is there and unusable, or a mesh that is starting.
        assert!(!local_by_default(&plain, "corrupt: malformed"));
        assert!(!local_by_default(&plain, ""));
        // `localOnly` is reported as itself.
        assert!(!local_by_default(&local_only, "local_only"));
        assert!(!local_by_default(&local_only, "absent"));
    }

    /// Only a bridge that is off on purpose is `inactive` with no error:
    /// the harness switch, and Windows, which has no bridge at all.
    #[test]
    fn a_bridge_off_on_purpose_is_inactive_and_a_failed_one_is_unavailable() {
        let home = std::env::temp_dir().join(format!("fbo-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]));
        std::fs::create_dir_all(&home).unwrap();
        for (error, off, state) in [
            (format!("disabled by {DISABLE_ENV}"), true, "inactive"),
            (NO_BRIDGE_ON_WINDOWS.to_string(), true, "inactive"),
            (BRIDGE_ELSEWHERE.to_string(), true, "inactive"),
            ("intercom socket already in use".to_string(), false, "unavailable"),
            ("parse config.json messaging: unknown field".to_string(), false, "unavailable"),
        ] {
            assert_eq!(bridge_off_on_purpose(&error), off, "{error}");
            let status = offline_network_status(&home, &error);
            assert_eq!(status.state, state, "{error}");
            // Switched off shows nothing; "another home has it" shows why.
            let shown = if off && error != BRIDGE_ELSEWHERE { "" } else { error.as_str() };
            assert_eq!(status.error, shown, "{error}");
            assert!(!status.enabled, "no bridge is running: {error}");
        }
        std::fs::remove_dir_all(home).unwrap();
    }

}

#[cfg(test)]
mod wake_tests {
    use std::time::Duration;

    #[tokio::test]
    async fn a_tick_that_comes_far_late_means_we_slept() {
        let clock = crate::clock::Clock::manual_for_test();
        clock.resume_at(1_000_000);
        let rt = super::engine::transport_runtime_on(Default::default(), clock.clone());
        let watch = tokio::spawn(rt.clone().watch_for_wake());
        let manual = clock.manual().unwrap();
        let armed = || async {
            tokio::time::timeout(Duration::from_secs(2), async {
                while !manual.status().pending.iter().any(|timer| timer.label == "intercom-wake") {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("no wake tick")
        };
        let woken = || rt.state.lock().unwrap().mesh.wake_epoch;
        for _ in 0..3 {
            armed().await;
            manual.advance(1_000);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        armed().await;
        assert_eq!(woken(), 0, "a tick on time is no wake");
        manual.advance(60_000);
        tokio::time::timeout(Duration::from_secs(2), async {
            while woken() == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the sleep was not noticed");
        assert_eq!(woken(), 1);
        watch.abort();
    }
}
