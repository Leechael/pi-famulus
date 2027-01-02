//! Sequential, generation-owned pinned relay transport.
#[cfg(test)]
use super::{
    directory::Target,
    store::recipient_receipt::Binding,
    submission::{self, Routing, Submission},
    wire::Deliver,
};
use super::{
    http_api, http_auth,
    manifest::{self, Invalid},
    ohttp::{bhttp, chunked, key_config::KeyConfig, rfc9458},
    wire::{self, Outcome, Push, Request, VERSION},
};
use crate::intercom::delivery;
use crate::wire::relay::Inbound;
#[cfg(test)]
use crate::intercom::mesh::handshake::{
    client_plain_websocket_upgrade, client_plain_websocket_upgrade_featured,
};
use crate::intercom::mesh::{
    handshake::{
        base64_decode, base64_encode, dial_https_relay_with_kx, dial_pinned_relay_with_kx,
        offers_wire2, HandshakeError, MeshStream, RelaySocket,
    },
    identity::{self, DeviceIdentity},
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use crate::intercom::frame::transfer_time;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(test)]
use std::net::SocketAddr;
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex as SyncMutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    net::TcpStream,
    sync::{mpsc, watch, Mutex as AsyncMutex, Notify},
    time::{timeout_at, Instant},
};
use tokio_tungstenite::tungstenite::Message;

const PUSH_QUEUE_BYTES: usize = 4 * 1024 * 1024;
const OHTTP_MAX_PENDING_ACKS: usize = 512;
/// Refusals that speak against streaming at all before `auto` mode polls.
const UNSUPPORTED_LIMIT: u32 = 2;
/// How long errors that may pass have to last before `auto` mode polls. Longer
/// once streaming has worked. Well below `SESSION_SILENCE` in any case.
/// TCP, TLS, upgrade and hello together (docs: relay client budgets).
const DIAL_TIME: Duration = Duration::from_secs(15);
const OHTTP_REQUEST_TIME: Duration = Duration::from_secs(35);
const NEW_STREAM_PATIENCE: Duration = Duration::from_secs(5);
const PROVEN_STREAM_PATIENCE: Duration = Duration::from_secs(15);
/// When `auto` mode tries streaming again. Doubles with each failure.
const STREAM_PROBE_AFTER: Duration = Duration::from_secs(if cfg!(test) { 4 } else { 300 });
const STREAM_PROBE_AFTER_MAX: Duration = Duration::from_secs(3600);
/// A stream after a failure is short: it only has to show that the path works,
/// and a path that swallows it holds up deliveries for no longer than this.
const SHORT_STREAM_WAIT: Duration = Duration::from_secs(3);
const SHORT_STREAM_TIME: Duration = Duration::from_secs(8);
/// A session without a successful receive for this long is given up.
const SESSION_SILENCE: Duration = Duration::from_secs(45);
/// Deliveries one receive may add, all of which may go to the same lane.
const RECEIVE_WINDOW: usize = 128;
/// A response may exceed its budget by framing and one item.
const RECEIVE_BYTES: usize = http_api::STREAM_BUDGET + 1024 * 1024;
/// Unsettled deliveries at which one session is paused.
const SESSION_WINDOW: Window = Window {
    items: delivery::DELIVERY_PER_TARGET - RECEIVE_WINDOW,
    bytes: 4 * 1024 * 1024,
};
/// The same once half of what the lanes hold is taken, so that sessions that
/// are stuck leave the other half to those that are not.
const TIGHT_SESSION_WINDOW: Window = Window {
    items: 16,
    bytes: 1024 * 1024,
};
const TIGHT_RECEIVE_WINDOW: usize = 32;
/// Unsettled deliveries at which nothing more fits for certain.
const TOTAL_WINDOW: Window = Window {
    items: delivery::DELIVERY_ITEMS - RECEIVE_WINDOW,
    bytes: delivery::DELIVERY_BYTES - RECEIVE_BYTES,
};
/// Distinct sessions with unsettled deliveries. A worker's lane may outlive its
/// last delivery for a moment.
const TOTAL_SESSIONS: usize =
    delivery::DELIVERY_TARGETS - RECEIVE_WINDOW - delivery::DELIVERY_WORKERS;
/// The end of a probe's wait, kept to read what arrived while the caller was
/// busy elsewhere.
const PROBE_GRACE: Duration = Duration::from_millis(500);
/// Bytes of deliveries a WebSocket may be sent ahead of what has been read; a
/// larger frame passes it alone. Every reply waits behind them, so on a slow
/// link they are the delay of each request: 8 s at 32 KiB/s.
const FLOW_BYTES: u64 = 256 * 1024;
/// How soon a receive that held something back asks again.
const PAUSED_WAIT: Duration = Duration::from_secs(1);

type BufferedPush = (Push, usize);

#[derive(Clone, Copy, Default)]
struct Window {
    items: usize,
    bytes: usize,
}

impl Window {
    fn reached(self, limit: Window) -> bool {
        self.items >= limit.items || self.bytes >= limit.bytes
    }

    /// How full it is, for comparing sessions.
    fn pressure(self) -> usize {
        let share = |used, limit| used * 1000 / limit;
        share(self.items, SESSION_WINDOW.items).max(share(self.bytes, SESSION_WINDOW.bytes))
    }
}

#[allow(clippy::large_enum_variant)]
enum Transport {
    DirectRpkWs { socket: MeshStream },
    ProxyHttpsWs { socket: MeshStream },
    Ohttp(Box<OhttpClient>),
}

impl Transport {
    fn socket_mut(&mut self) -> Option<&mut MeshStream> {
        match self {
            Self::DirectRpkWs { socket } | Self::ProxyHttpsWs { socket } => Some(socket),
            Self::Ohttp(_) => None,
        }
    }
}

#[derive(Clone)]
struct OhttpCtx {
    origin_scheme: String,
    origin_authority: String,
    pin: [u8; 32],
    root_fp: String,
    device: Arc<DeviceIdentity>,
    credential: Vec<u8>,
    authority: bool,
    /// Lease of this client session, assigned by the relay on `open`.
    lease: String,
    ohttp_relay: String,
    ohttp_gateway: String,
    http: reqwest::Client,
    keys: Arc<AsyncMutex<Option<KeyConfig>>>,
    active_label: Arc<SyncMutex<&'static str>>,
    pending_acks: Arc<SyncMutex<Vec<String>>>,
    inflow: Inflow,
}

struct OhttpClient {
    ctx: OhttpCtx,
    events_rx: mpsc::Receiver<(Push, Slot)>,
    stop: watch::Sender<bool>,
    bg_task: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for OhttpClient {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        if let Some(task) = self.bg_task.take() {
            task.abort();
        }
    }
}

/// A ping whose answer, or anything else, has yet to arrive.
struct Probe {
    sent: Instant,
    /// How long the relay may send nothing at all.
    within: Duration,
    deadline: Instant,
    /// Bytes read from the socket when `deadline` was set.
    read: u64,
    /// The wait has run out, and only the grace is left.
    late: bool,
}

pub(crate) struct Client {
    transport: Transport,
    features: wire::Features,
    /// When the last WebSocket frame was read.
    heard: Instant,
    probe: Option<Probe>,
    /// Unsettled deliveries of a WebSocket; HTTP receives have their own.
    inflow: Inflow,
    /// Deliveries, and bytes of their frames, handed out on this connection.
    received: (u64, u64),
    /// The last `flow` request.
    flow: Option<SentFlow>,
    tls_kx: String,
    pushes: VecDeque<BufferedPush>,
    push_bytes: usize,
    // Set before the request write and cleared only by its correlated reply.
    // Cancelling `call` therefore poisons this sequential stream.
    in_flight: bool,
    inflight_ping: Option<(u64, Instant)>,
    last_rtt_ms: Option<u64>,
    /// Bytes read from the socket so far; stays 0 over OHTTP.
    inbound: Arc<AtomicU64>,
    /// The link speaks the v2 wire protocol.
    wire2: bool,
    reader: crate::wire::Reader,
}

#[cfg(test)]
pub(crate) struct ValidatedDelivery {
    pub routing: Routing,
    pub origin: String,
    pub member: Vec<u8>,
    pub dispatch_deadline_ms: u64,
    pub opaque: Vec<u8>,
    pub fixture_bytes: Vec<u8>,
}

#[cfg(test)]
impl ValidatedDelivery {
    pub(crate) fn binding(&self, root: &[u8]) -> Binding {
        Binding {
            root: identity::fingerprint(root),
            origin_device_id: self.origin.clone(),
            recipient_device_id: self.routing.expected_recipient_device_id.clone(),
            to_session: self.routing.to_session.clone(),
            message_id: self.routing.message_id.clone(),
            envelope_commitment: manifest::digest(&self.opaque),
        }
    }

    pub(crate) fn verify(
        delivery: Deliver,
        root: &[u8],
        recipient: &DeviceIdentity,
        session: &str,
        now: u64,
    ) -> Result<Self, Invalid> {
        let member = manifest::member(root, manifest::strict_base64(&delivery.member)?, now)?;
        let opaque = manifest::strict_base64(&delivery.opaque)?;
        let (signed, fixture_bytes) = submission::open(root, &member, &opaque, now)?;
        if delivery.origin_device_id != identity::fingerprint(&member.spki)
            || signed != delivery.routing
            || signed.expected_recipient_device_id != identity::fingerprint(recipient.spki())
            || signed.to_session != session
        {
            return Err(Invalid);
        }
        // Relay deadline is diagnostic, never validation time or signed expiry.
        Ok(Self {
            routing: signed,
            origin: delivery.origin_device_id,
            dispatch_deadline_ms: delivery.dispatch_deadline_ms,
            member: member.evidence.signed_bytes,
            fixture_bytes: fixture_bytes.to_vec(),
            opaque,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum DialError {
    Transport,
    /// The relay itself refused the timestamp or a repeated request.
    Clock,
    Pin,
    Admission,
}

#[derive(Clone, Debug)]
pub(crate) enum OnboardingError {
    Transport,
    Clock,
    Pin,
    RootOffline,
    Refused(#[allow(dead_code)] String),
}

impl Client {
    #[cfg(test)]
    pub(crate) async fn connect(
        addr: SocketAddr,
        pin: [u8; 32],
        root: &[u8],
        device: &DeviceIdentity,
        credential: &[u8],
    ) -> Result<Self, Invalid> {
        let url = reqwest::Url::parse(&format!("wss://{addr}/relay/v1")).map_err(|_| Invalid)?;
        Self::dial(&url, pin, root, device, credential)
            .await
            .map_err(|_| Invalid)
    }

    #[allow(dead_code)]
    pub(crate) async fn dial(
        url: &reqwest::Url,
        pin: [u8; 32],
        root: &[u8],
        device: &DeviceIdentity,
        credential: &[u8],
    ) -> Result<Self, DialError> {
        Self::dial_with_authority(url, pin, root, device, credential, false).await
    }

    /// The bytes held of a frame whose chunks are still arriving.
    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        self.reader.held()
    }

    pub(crate) fn inbound(&self) -> Arc<AtomicU64> {
        self.inbound.clone()
    }

    pub(crate) fn tls_kx(&self) -> &str {
        &self.tls_kx
    }

    /// What the relay of this connection advertised.
    pub(crate) fn features(&self) -> wire::Features {
        self.features
    }

    pub(crate) fn transport_label(&self) -> &'static str {
        match &self.transport {
            Transport::DirectRpkWs { .. } => "rpk-ws",
            Transport::ProxyHttpsWs { .. } => "https-ws",
            Transport::Ohttp(client) => *client.ctx.active_label.lock().unwrap(),
        }
    }

    pub(crate) async fn dial_with_authority(
        url: &reqwest::Url,
        pin: [u8; 32],
        root: &[u8],
        device: &DeviceIdentity,
        credential: &[u8],
        authority: bool,
    ) -> Result<Self, DialError> {
        let deadline = Instant::now() + DIAL_TIME;
        let authority_host = url
            .as_str()
            .strip_prefix("wss://")
            .and_then(|s| s.strip_suffix(url.path()))
            .ok_or(DialError::Transport)?;
        timeout_at(deadline, async {
            let host = url
                .host_str()
                .ok_or(DialError::Transport)?
                .trim_matches(['[', ']']);
            let port = url.port_or_known_default().ok_or(DialError::Transport)?;
            let tcp = TcpStream::connect((host, port))
                .await
                .map_err(|_| DialError::Transport)?;
            let RelaySocket {
                stream: mut ws,
                tls_kx,
                inbound,
                features,
                wire2,
            } = dial_pinned_relay_with_kx(tcp, device, pin, authority_host, deadline, offers_wire2())
                    .await
                    .map_err(|err| {
                        if matches!(err, HandshakeError::UnexpectedPeer) {
                            DialError::Pin
                        } else {
                            DialError::Transport
                        }
                    })?;
            let root = identity::fingerprint(root);
            ws.send(
                wire::frame(&serde_json::json!({
                    "type": "relay_hello",
                    "v": VERSION,
                    "root": root,
                    "member": base64_encode(credential),
                    "authority": authority,
                }))
                .ok_or(DialError::Admission)?,
            )
            .await
            .map_err(|_| DialError::Transport)?;
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Ready {
                #[serde(rename = "type")]
                kind: String,
                v: u8,
                root: String,
                device: String,
            }
            let Ready {
                kind,
                v,
                root: admitted_root,
                device: admitted_device,
            } = read(&mut ws).await.map_err(|_| DialError::Admission)?;
            if kind != "relay_ready"
                || v != VERSION
                || admitted_root != root
                || admitted_device != identity::fingerprint(device.spki())
            {
                return Err(DialError::Admission);
            }
            Self {
                transport: Transport::DirectRpkWs { socket: ws },
                features: wire::Features::parse(features.as_deref()),
                heard: Instant::now(),
                probe: None,
                inflow: Inflow::default(),
                received: (0, 0),
                flow: None,
                tls_kx,
                pushes: VecDeque::new(),
                push_bytes: 0,
                in_flight: false,
                inflight_ping: None,
                last_rtt_ms: None,
                inbound,
                wire2,
                reader: Default::default(),
            }
            .ready()
            .await
        })
        .await
        .map_err(|_| DialError::Transport)?
    }

    pub(crate) async fn dial_https_with_authority(
        url: &reqwest::Url,
        pin: [u8; 32],
        root: &[u8],
        device: &DeviceIdentity,
        credential: &[u8],
        authority: bool,
    ) -> Result<Self, DialError> {
        let deadline = Instant::now() + DIAL_TIME;
        let authority_host = url
            .host_str()
            .ok_or(DialError::Transport)?
            .trim_matches(['[', ']']);
        let host_header = url
            .as_str()
            .strip_prefix("wss://")
            .or_else(|| url.as_str().strip_prefix("https://"))
            .and_then(|s| s.strip_suffix(url.path()))
            .ok_or(DialError::Transport)?;
        timeout_at(deadline, async {
            let host = url
                .host_str()
                .ok_or(DialError::Transport)?
                .trim_matches(['[', ']']);
            let port = url.port_or_known_default().ok_or(DialError::Transport)?;
            let tcp = TcpStream::connect((host, port))
                .await
                .map_err(|_| DialError::Transport)?;
            let RelaySocket {
                stream: mut ws,
                tls_kx,
                inbound,
                features,
                wire2,
            } = dial_https_relay_with_kx(tcp, authority_host, host_header, deadline)
                    .await
                    .map_err(|_| DialError::Transport)?;
            app_authenticated(
                &mut ws,
                pin,
                root,
                device,
                credential,
                authority,
                host_header,
                None,
            )
            .await?;
            Self {
                transport: Transport::ProxyHttpsWs { socket: ws },
                features: wire::Features::parse(features.as_deref()),
                heard: Instant::now(),
                probe: None,
                inflow: Inflow::default(),
                received: (0, 0),
                flow: None,
                tls_kx,
                pushes: VecDeque::new(),
                push_bytes: 0,
                in_flight: false,
                inflight_ping: None,
                last_rtt_ms: None,
                inbound,
                wire2,
                reader: Default::default(),
            }
            .ready()
            .await
        })
        .await
        .map_err(|_| DialError::Transport)?
    }

    #[cfg(test)]
    pub(crate) async fn dial_proxy_plain(
        addr: std::net::SocketAddr,
        pin: [u8; 32],
        root: &[u8],
        device: &DeviceIdentity,
        credential: &[u8],
        authority_host: &str,
    ) -> Result<Self, DialError> {
        let deadline = Instant::now() + DIAL_TIME;
        let tcp = TcpStream::connect(addr)
            .await
            .map_err(|_| DialError::Transport)?;
        let RelaySocket {
            stream: mut ws,
            features,
            wire2,
            ..
        } = client_plain_websocket_upgrade_featured(tcp, authority_host, deadline)
            .await
            .map_err(|_| DialError::Transport)?;
        app_authenticated(
            &mut ws,
            pin,
            root,
            device,
            credential,
            false,
            authority_host,
            None,
        )
        .await?;
        Self {
            transport: Transport::ProxyHttpsWs { socket: ws },
            features: wire::Features::parse(features.as_deref()),
            heard: Instant::now(),
            probe: None,
            inflow: Inflow::default(),
            received: (0, 0),
            flow: None,
            tls_kx: String::new(),
            pushes: VecDeque::new(),
            push_bytes: 0,
            in_flight: false,
            inflight_ping: None,
            last_rtt_ms: None,
            inbound: Arc::default(),
            wire2,
            reader: Default::default(),
        }
        .ready()
        .await
    }

    #[cfg(test)]
    pub(crate) async fn request_credential_proxy(
        addr: SocketAddr,
        pin: [u8; 32],
        root: &[u8],
        device: &DeviceIdentity,
        credential: &[u8],
        presentation_kind: &str,
        authority_host: &str,
    ) -> Result<Vec<u8>, OnboardingError> {
        let deadline = Instant::now() + DIAL_TIME;
        let tcp = TcpStream::connect(addr)
            .await
            .map_err(|_| OnboardingError::Transport)?;
        let mut ws = client_plain_websocket_upgrade(tcp, authority_host, deadline)
            .await
            .map_err(|_| OnboardingError::Transport)?;
        app_auth_hello(
            &mut ws,
            pin,
            root,
            device,
            credential,
            false,
            authority_host,
            Some(presentation_kind),
        )
        .await
        .map_err(|err| match err {
            DialError::Pin => OnboardingError::Pin,
            _ => OnboardingError::Transport,
        })?;
        #[derive(Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
        enum CredentialReply {
            RelayCredential {
                v: u8,
                member: String,
            },
            RelayError {
                #[allow(dead_code)]
                v: u8,
                code: String,
                message: String,
            },
        }
        match read::<CredentialReply>(&mut ws)
            .await
            .map_err(|_| OnboardingError::Transport)?
        {
            CredentialReply::RelayCredential { v, member } if v == VERSION => {
                manifest::strict_base64(&member)
                    .map_err(|_| OnboardingError::Refused("invalid credential encoding".into()))
            }
            CredentialReply::RelayError { code, .. } if code == "root_offline" => {
                Err(OnboardingError::RootOffline)
            }
            CredentialReply::RelayError { message, .. } => Err(OnboardingError::Refused(message)),
            _ => Err(OnboardingError::Transport),
        }
    }

    pub(crate) async fn request_credential(
        url: &reqwest::Url,
        pin: [u8; 32],
        root: &[u8],
        device: &DeviceIdentity,
        credential: &[u8],
        presentation_kind: &str,
        https: bool,
    ) -> Result<Vec<u8>, OnboardingError> {
        let deadline = Instant::now() + DIAL_TIME;
        let authority_host = url
            .as_str()
            .strip_prefix("wss://")
            .or_else(|| url.as_str().strip_prefix("https://"))
            .and_then(|s| s.strip_suffix(url.path()))
            .ok_or(OnboardingError::Transport)?;
        timeout_at(deadline, async {
            let host = url
                .host_str()
                .ok_or(OnboardingError::Transport)?
                .trim_matches(['[', ']']);
            let port = url
                .port_or_known_default()
                .ok_or(OnboardingError::Transport)?;
            let tcp = TcpStream::connect((host, port))
                .await
                .map_err(|_| OnboardingError::Transport)?;
            let mut ws = if https {
                let RelaySocket { stream: mut ws, .. } = dial_https_relay_with_kx(tcp, host, authority_host, deadline)
                    .await
                    .map_err(|_| OnboardingError::Transport)?;
                app_auth_hello(
                    &mut ws,
                    pin,
                    root,
                    device,
                    credential,
                    false,
                    authority_host,
                    Some(presentation_kind),
                )
                .await
                .map_err(|err| match err {
                    DialError::Pin => OnboardingError::Pin,
                    _ => OnboardingError::Transport,
                })?;
                ws
            } else {
                // The restricted flow stays JSON whatever the upgrade agreed.
                let RelaySocket { stream: ws, .. } = dial_pinned_relay_with_kx(tcp, device, pin, authority_host, deadline, false)
                    .await
                    .map_err(|err| {
                        if matches!(err, HandshakeError::UnexpectedPeer) {
                            OnboardingError::Pin
                        } else {
                            OnboardingError::Transport
                        }
                    })?;
                let root_fp = identity::fingerprint(root);
                let mut ws = ws;
                ws.send(
                    wire::frame(&serde_json::json!({
                        "type": "relay_hello",
                        "v": VERSION,
                        "root": root_fp,
                        "member": base64_encode(credential),
                        "presentation_kind": presentation_kind,
                    }))
                    .ok_or(OnboardingError::Transport)?,
                )
                .await
                .map_err(|_| OnboardingError::Transport)?;
                ws
            };
            #[derive(Deserialize)]
            #[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
            enum CredentialReply {
                RelayCredential {
                    v: u8,
                    member: String,
                },
                RelayError {
                    #[allow(dead_code)]
                    v: u8,
                    code: String,
                    message: String,
                },
            }
            match read::<CredentialReply>(&mut ws)
                .await
                .map_err(|_| OnboardingError::Transport)?
            {
                CredentialReply::RelayCredential { v, member } if v == VERSION => {
                    manifest::strict_base64(&member)
                        .map_err(|_| OnboardingError::Refused("invalid credential encoding".into()))
                }
                CredentialReply::RelayError { code, .. } if code == "root_offline" => {
                    Err(OnboardingError::RootOffline)
                }
                CredentialReply::RelayError { message, .. } => {
                    Err(OnboardingError::Refused(message))
                }
                _ => Err(OnboardingError::Transport),
            }
        })
        .await
        .map_err(|_| OnboardingError::Transport)?
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn dial_ohttp(
        url: &reqwest::Url,
        pin: [u8; 32],
        root: &[u8],
        device: Arc<DeviceIdentity>,
        credential: &[u8],
        authority: bool,
        ohttp_relay: &str,
        ohttp_gateway: Option<&str>,
        streaming_mode: &str,
    ) -> Result<Self, DialError> {
        Self::dial_ohttp_inner(
            url,
            pin,
            root,
            device,
            credential,
            authority,
            ohttp_relay,
            ohttp_gateway,
            streaming_mode,
            true,
        )
        .await
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn dial_ohttp_for_test(
        url: &reqwest::Url,
        pin: [u8; 32],
        root: &[u8],
        device: Arc<DeviceIdentity>,
        credential: &[u8],
        authority: bool,
        ohttp_relay: &str,
        ohttp_gateway: Option<&str>,
        streaming_mode: &str,
    ) -> Result<Self, DialError> {
        Self::dial_ohttp_inner(
            url,
            pin,
            root,
            device,
            credential,
            authority,
            ohttp_relay,
            ohttp_gateway,
            streaming_mode,
            false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn dial_ohttp_inner(
        url: &reqwest::Url,
        pin: [u8; 32],
        root: &[u8],
        device: Arc<DeviceIdentity>,
        credential: &[u8],
        authority: bool,
        ohttp_relay: &str,
        ohttp_gateway: Option<&str>,
        streaming_mode: &str,
        https_only: bool,
    ) -> Result<Self, DialError> {
        let mode = match streaming_mode {
            "chunked" => "chunked",
            "poll" => "poll",
            _ => "auto",
        };
        let initial_label = if mode == "poll" {
            "ohttp-poll"
        } else {
            "ohttp-chunked"
        };
        let http = build_ohttp_http_client(https_only)?;
        let (origin_scheme, origin_authority, default_gw) = origin_parts(url)?;
        let gateway = ohttp_gateway.unwrap_or(&default_gw).to_string();
        let mut ctx = OhttpCtx {
            origin_scheme,
            origin_authority,
            pin,
            root_fp: identity::fingerprint(root),
            device,
            credential: credential.to_vec(),
            authority,
            lease: String::new(),
            ohttp_relay: ohttp_relay.to_string(),
            ohttp_gateway: gateway,
            http,
            keys: Arc::new(AsyncMutex::new(None)),
            active_label: Arc::new(SyncMutex::new(initial_label)),
            pending_acks: Arc::new(SyncMutex::new(Vec::new())),
            inflow: Inflow::default(),
        };
        // Authenticate eagerly, prime the cached KeyConfig and start a fresh
        // session. This ends the previous one and releases its claims.
        let started = Instant::now();
        let resp = ctx
            .signed_post(http_api::OPEN_PATH, b"{}", "", authority)
            .await?;
        let rtt_ms = started.elapsed().as_millis() as u64;
        match resp.status {
            200 => {}
            401 | 403 => return Err(DialError::Admission),
            425 => return Err(DialError::Clock),
            _ => return Err(DialError::Transport),
        }
        let features =
            wire::Features::parse(find_bhttp_header(&resp.headers, wire::FEATURES_HEADER));
        ctx.lease = serde_json::from_slice::<http_api::OpenResponse>(&resp.content)
            .map_err(|_| DialError::Transport)?
            .lease;
        let (events_tx, events_rx) = mpsc::channel(64);
        let (stop, stop_rx) = watch::channel(false);
        let bg_ctx = ctx.clone();
        let bg_mode = mode.to_string();
        let bg_task = tokio::spawn(async move {
            ohttp_receive_loop(bg_ctx, bg_mode, events_tx, stop_rx).await;
        });
        Ok(Self {
            features,
            heard: Instant::now(),
            probe: None,
            inflow: Inflow::default(),
            received: (0, 0),
            flow: None,
            wire2: false,
            reader: Default::default(),
            transport: Transport::Ohttp(Box::new(OhttpClient {
                ctx,
                events_rx,
                stop,
                bg_task: Some(bg_task),
            })),
            tls_kx: String::new(),
            pushes: VecDeque::new(),
            push_bytes: 0,
            in_flight: false,
            inflight_ping: None,
            last_rtt_ms: Some(rtt_ms),
            inbound: Arc::default(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn request_credential_ohttp(
        url: &reqwest::Url,
        pin: [u8; 32],
        root: &[u8],
        device: &DeviceIdentity,
        credential: &[u8],
        presentation_kind: &str,
        ohttp_relay: &str,
        ohttp_gateway: Option<&str>,
    ) -> Result<Vec<u8>, OnboardingError> {
        Self::request_credential_ohttp_inner(
            url,
            pin,
            root,
            device,
            credential,
            presentation_kind,
            ohttp_relay,
            ohttp_gateway,
            true,
        )
        .await
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn request_credential_ohttp_for_test(
        url: &reqwest::Url,
        pin: [u8; 32],
        root: &[u8],
        device: &DeviceIdentity,
        credential: &[u8],
        presentation_kind: &str,
        ohttp_relay: &str,
        ohttp_gateway: Option<&str>,
    ) -> Result<Vec<u8>, OnboardingError> {
        Self::request_credential_ohttp_inner(
            url,
            pin,
            root,
            device,
            credential,
            presentation_kind,
            ohttp_relay,
            ohttp_gateway,
            false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn request_credential_ohttp_inner(
        url: &reqwest::Url,
        pin: [u8; 32],
        root: &[u8],
        device: &DeviceIdentity,
        credential: &[u8],
        presentation_kind: &str,
        ohttp_relay: &str,
        ohttp_gateway: Option<&str>,
        https_only: bool,
    ) -> Result<Vec<u8>, OnboardingError> {
        let http = build_ohttp_http_client(https_only).map_err(|_| OnboardingError::Transport)?;
        let (origin_scheme, origin_authority, default_gw) =
            origin_parts(url).map_err(|_| OnboardingError::Transport)?;
        let gateway = ohttp_gateway.unwrap_or(&default_gw).to_string();
        let root_fp = identity::fingerprint(root);
        let keys = Arc::new(AsyncMutex::new(None));
        let resp = ohttp_signed_post_raw(
            &http,
            &keys,
            &gateway,
            ohttp_relay,
            &origin_scheme,
            &origin_authority,
            pin,
            &root_fp,
            device,
            credential,
            http_api::RPC_PATH,
            b"{}",
            presentation_kind,
            false,
            "",
        )
        .await
        .map_err(|err| match err {
            DialError::Pin => OnboardingError::Pin,
            DialError::Admission => OnboardingError::Refused("admission rejected".into()),
            DialError::Transport => OnboardingError::Transport,
            DialError::Clock => OnboardingError::Clock,
        })?;
        match resp.status {
            200 => {}
            401 | 403 => return Err(OnboardingError::Refused("admission rejected".into())),
            425 => return Err(OnboardingError::Clock),
            _ => return Err(OnboardingError::Transport),
        }
        #[derive(Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
        enum CredentialReply {
            RelayCredential {
                v: u8,
                member: String,
            },
            RelayError {
                #[allow(dead_code)]
                v: u8,
                code: String,
                message: String,
            },
        }
        match serde_json::from_slice::<CredentialReply>(&resp.content)
            .map_err(|_| OnboardingError::Transport)?
        {
            CredentialReply::RelayCredential { v, member } if v == VERSION => {
                manifest::strict_base64(&member)
                    .map_err(|_| OnboardingError::Refused("invalid credential encoding".into()))
            }
            CredentialReply::RelayError { code, .. } if code == "root_offline" => {
                Err(OnboardingError::RootOffline)
            }
            CredentialReply::RelayError { message, .. } => Err(OnboardingError::Refused(message)),
            _ => Err(OnboardingError::Transport),
        }
    }

    pub(crate) async fn send_ping(&mut self, seq: u64) -> Result<(), Invalid> {
        if self.in_flight {
            return Ok(());
        }
        let Some(socket) = self.transport.socket_mut() else {
            // Do not burn OHTTP request quota on keepalive pings.
            return Ok(());
        };
        self.inflight_ping = Some((seq, Instant::now()));
        socket
            .send(Message::Ping(seq.to_be_bytes().to_vec().into()))
            .await
            .map_err(|_| Invalid)
    }

    /// A v2 link starts with each end's settings.
    async fn ready(mut self) -> Result<Self, DialError> {
        if self.wire2 {
            let settings = Message::Binary(crate::wire::settings().into());
            let socket = self.transport.socket_mut().ok_or(DialError::Transport)?;
            socket
                .send(settings)
                .await
                .map_err(|_| DialError::Transport)?;
        }
        Ok(self)
    }

    /// A request as the socket takes it: one text message, or the binary
    /// messages of a v2 link.
    fn messages(&self, request: &Request) -> Result<Vec<Message>, Invalid> {
        if !self.wire2 {
            return Ok(vec![wire::frame(request).ok_or(Invalid)?]);
        }
        let frame = crate::wire::relay::request(request).ok_or(Invalid)?;
        let encoded = crate::wire::encode(&frame).ok_or(Invalid)?;
        Ok(crate::wire::split(encoded)
            .into_iter()
            .map(|piece| Message::Binary(piece.into()))
            .collect())
    }

    #[cfg(test)]
    pub(crate) fn speaks_wire2(&self) -> bool {
        self.wire2
    }

    pub(crate) fn is_ohttp(&self) -> bool {
        matches!(self.transport, Transport::Ohttp(_))
    }

    /// Asks a WebSocket relay for a sign of life within `within`. A probe
    /// already out is held to the shorter of the two waits. Nothing over HTTP,
    /// whose requests have their own limits.
    pub(crate) async fn probe(&mut self, within: Duration) -> Result<(), Invalid> {
        let now = Instant::now();
        let waiting = self.probe_deadline().is_some();
        if let Some(probe) = self.probe.as_mut().filter(|_| waiting) {
            probe.within = probe.within.min(within);
            probe.deadline = probe.deadline.min(now + probe.within - PROBE_GRACE);
            return Ok(());
        }
        if self.in_flight {
            return Ok(());
        }
        let read = self.inbound.load(Ordering::Relaxed);
        let Some(socket) = self.transport.socket_mut() else {
            return Ok(());
        };
        self.probe = Some(Probe {
            sent: now,
            within,
            deadline: now + within - PROBE_GRACE,
            read,
            late: false,
        });
        socket
            .send(Message::Ping(Vec::new().into()))
            .await
            .map_err(|_| Invalid)
    }

    /// While a probe is unanswered.
    pub(crate) fn probe_deadline(&self) -> Option<Instant> {
        self.probe
            .as_ref()
            .filter(|probe| self.heard < probe.sent)
            .map(|probe| probe.deadline)
    }

    /// To be called at the deadline: true once the relay counts as gone. A
    /// frame that is still arriving is a sign of life, however large it is.
    pub(crate) fn probe_expired(&mut self) -> bool {
        let read = self.inbound.load(Ordering::Relaxed);
        let Some(probe) = self.probe.as_mut() else {
            return false;
        };
        let now = Instant::now();
        if read != probe.read {
            probe.read = read;
            probe.late = false;
            probe.deadline = now + probe.within - PROBE_GRACE;
        } else if !probe.late {
            probe.late = true;
            probe.deadline = now + PROBE_GRACE;
        } else {
            return true;
        }
        false
    }

    pub(crate) fn take_rtt_ms(&mut self) -> Option<u64> {
        self.last_rtt_ms.take()
    }

    fn record_pong(&mut self, payload: &[u8]) {
        if payload.len() != 8 {
            return;
        }
        let Some((seq, sent_at)) = self.inflight_ping else {
            return;
        };
        let mut buf = [0u8; 8];
        buf.copy_from_slice(payload);
        if u64::from_be_bytes(buf) == seq {
            self.last_rtt_ms = Some(sent_at.elapsed().as_millis() as u64);
            self.inflight_ping = None;
        }
    }

    /// The next reply or push, with the bytes it counts for. None for a pong
    /// the caller asked to be told of.
    async fn read_inbound(
        &mut self,
        return_on_pong: bool,
    ) -> Result<Option<(Inbound, usize)>, Invalid> {
        loop {
            let next = {
                let socket = self.transport.socket_mut().ok_or(Invalid)?;
                socket.next().await
            };
            if matches!(next, Some(Ok(_))) {
                self.heard = Instant::now();
            }
            match next {
                Some(Ok(Message::Text(text))) if !self.wire2 => {
                    #[derive(Deserialize)]
                    struct Reply {
                        id: String,
                        rpc_reply: bool,
                        #[serde(flatten)]
                        outcome: Outcome,
                    }
                    let inbound = match serde_json::from_str::<Reply>(&text) {
                        Ok(reply) if reply.rpc_reply => Inbound::Reply {
                            id: reply.id,
                            outcome: reply.outcome,
                        },
                        Ok(_) => return Err(Invalid),
                        Err(_) => Inbound::Push(serde_json::from_str(&text).map_err(|_| Invalid)?),
                    };
                    return Ok(Some((inbound, text.len())));
                }
                Some(Ok(Message::Binary(bytes))) if self.wire2 => {
                    // A chunk that does not complete a frame leaves nothing.
                    match self.reader.read(&bytes).map_err(|_| Invalid)? {
                        Some((frame, bytes)) if !frame.is_settings() => {
                            let inbound = Inbound::try_from(frame).map_err(|_| Invalid)?;
                            return Ok(Some((inbound, bytes)));
                        }
                        _ => {}
                    }
                }
                Some(Ok(Message::Ping(_))) => {
                    let socket = self.transport.socket_mut().ok_or(Invalid)?;
                    socket.flush().await.map_err(|_| Invalid)?
                }
                Some(Ok(Message::Pong(payload))) => {
                    self.record_pong(&payload);
                    if return_on_pong {
                        return Ok(None);
                    }
                }
                _ => return Err(Invalid),
            }
        }
    }

    /// A delivery counts against the receive window until its slot is dropped.
    pub(crate) async fn next_event(&mut self) -> Result<Option<(Push, Slot)>, Invalid> {
        if self.in_flight {
            return Err(Invalid);
        }
        if let Some((push, bytes)) = self.pushes.pop_front() {
            self.push_bytes = self.push_bytes.saturating_sub(bytes);
            return Ok(Some(self.hand_out(push, bytes)));
        }
        if let Transport::Ohttp(client) = &mut self.transport {
            return match client.events_rx.recv().await {
                Some(event) => Ok(Some(event)),
                None => Err(Invalid),
            };
        }
        match self.read_inbound(true).await? {
            None => Ok(None),
            Some((Inbound::Push(push), bytes)) => Ok(Some(self.hand_out(push, bytes))),
            Some((Inbound::Reply { .. }, _)) => Err(Invalid),
        }
    }

    fn hand_out(&mut self, push: Push, bytes: usize) -> (Push, Slot) {
        if matches!(push, Push::Deliver(_)) {
            self.received.0 += 1;
            self.received.1 += bytes as u64;
        }
        self.inflow.track(push)
    }

    /// Wakes when a delivery of this connection settles, so that `flow_update`
    /// may have something new.
    pub(crate) fn settled(&self) -> Arc<Notify> {
        self.inflow.1.clone()
    }

    /// The `flow` request due now, which the caller must send. None for a relay
    /// without `session-pause`, and over HTTP.
    pub(crate) fn flow_update(&mut self) -> Option<Request> {
        if !self.features.session_pause || self.transport.socket_mut().is_none() {
            return None;
        }
        let (window, mut paused) = self.inflow.window();
        paused.sort();
        let window = window as u64;
        let deliveries = self.received.0 + window;
        let bytes = self.received.1 + if window == 0 { 0 } else { FLOW_BYTES };
        let due = self.flow.as_ref().is_none_or(|sent| {
            sent.paused != paused
                || deliveries >= sent.deliveries + (window / 4).max(1)
                || bytes >= sent.bytes + FLOW_BYTES / 2
                || (window == 0 && deliveries < sent.deliveries)
        });
        if !due {
            return None;
        }
        self.flow = Some(SentFlow {
            paused: paused.clone(),
            deliveries,
            bytes,
        });
        Some(Request::Flow {
            v: VERSION,
            id: uuid::Uuid::new_v4().to_string(),
            paused,
            deliveries,
            bytes,
        })
    }

    #[cfg(any(test, feature = "test-clock"))]
    pub(crate) async fn next_push(&mut self) -> Result<Push, Invalid> {
        loop {
            if let Some((push, _slot)) = self.next_event().await? {
                return Ok(push);
            }
        }
    }

    pub(crate) async fn call(&mut self, request: Request) -> Result<Outcome, Invalid> {
        if self.in_flight {
            return Err(Invalid);
        }
        if let Transport::Ohttp(client) = &mut self.transport {
            let body = serde_json::to_vec(&request).map_err(|_| Invalid)?;
            let started = Instant::now();
            let mut backoff = Duration::from_millis(250);
            let resp = loop {
                let resp = client
                    .ctx
                    .signed_post(http_api::RPC_PATH, &body, "", client.ctx.authority)
                    .await
                    .map_err(|_| Invalid)?;
                // Over quota: refused before it was carried out. The caller's
                // deadline ends the retries, and with them this session.
                if resp.status != 429 {
                    break resp;
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(2));
            };
            self.last_rtt_ms = Some(started.elapsed().as_millis() as u64);
            if resp.status != 200 {
                return Err(Invalid);
            }
            let outcome: Outcome = serde_json::from_slice(&resp.content).map_err(|_| Invalid)?;
            if !validate_outcome(&request, &outcome) {
                return Err(Invalid);
            }
            return Ok(outcome);
        }
        let messages = self.messages(&request)?;
        self.in_flight = true;
        for message in messages {
            self.transport
                .socket_mut()
                .ok_or(Invalid)?
                .send(message)
                .await
                .map_err(|_| Invalid)?;
        }
        let (id, outcome) = loop {
            match self.read_inbound(false).await?.ok_or(Invalid)? {
                (Inbound::Reply { id, outcome }, _) => break (id, outcome),
                (Inbound::Push(push), bytes) => {
                    if self.push_bytes.saturating_add(bytes) > PUSH_QUEUE_BYTES {
                        return Err(Invalid);
                    }
                    self.pushes.push_back((push, bytes));
                    self.push_bytes += bytes;
                }
            }
        };
        if id != request.id() || !validate_outcome(&request, &outcome) {
            return Err(Invalid);
        }
        self.in_flight = false;
        Ok(outcome)
    }

    #[cfg(test)]
    pub(crate) async fn send(
        &mut self,
        root: &[u8],
        device: &DeviceIdentity,
        credential: &[u8],
        target: &Target,
        routing: Routing,
        opaque: &[u8],
    ) -> Result<Outcome, Invalid> {
        if routing.to_session != target.session()
            || routing.expected_recipient_device_id != target.device()
            || !target.belongs_to(root)
        {
            return Err(Invalid);
        }
        let id = routing.message_id.clone();
        let submission = Submission::sign(root, device, credential, routing, opaque)?;
        let outcome = self
            .call(Request::Send {
                v: VERSION,
                id: uuid::Uuid::new_v4().to_string(),
                submission,
            })
            .await?;
        if matches!(&outcome, Outcome::Accepted { message_id, .. } if message_id != &id) {
            return Err(Invalid);
        }
        Ok(outcome)
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn app_auth_hello(
    ws: &mut MeshStream,
    pin: [u8; 32],
    root: &[u8],
    device: &DeviceIdentity,
    credential: &[u8],
    authority: bool,
    authority_host: &str,
    presentation_kind: Option<&str>,
) -> Result<String, DialError> {
    let client_nonce = super::app_auth::random_nonce().map_err(|_| DialError::Transport)?;
    ws.send(
        super::wire::frame(&serde_json::json!({
            "type": "relay_init",
            "v": VERSION,
            "client_nonce": super::app_auth::encode_nonce(&client_nonce),
            "authority": authority_host,
        }))
        .ok_or(DialError::Admission)?,
    )
    .await
    .map_err(|_| DialError::Transport)?;
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Challenge {
        #[serde(rename = "type")]
        kind: String,
        v: u8,
        server_nonce: String,
        relay_spki: String,
        sig: String,
    }
    let challenge: Challenge = read(ws).await.map_err(|_| DialError::Admission)?;
    if challenge.kind != "relay_challenge" || challenge.v != VERSION {
        return Err(DialError::Admission);
    }
    let relay_spki = base64_decode(&challenge.relay_spki).ok_or(DialError::Pin)?;
    if !super::app_auth::pin_matches(&relay_spki, pin) {
        return Err(DialError::Pin);
    }
    let server_nonce =
        super::app_auth::decode_nonce(&challenge.server_nonce).ok_or(DialError::Pin)?;
    let sig = base64_decode(&challenge.sig).ok_or(DialError::Pin)?;
    let server_transcript = super::app_auth::server_transcript(
        &client_nonce,
        &server_nonce,
        &relay_spki,
        authority_host,
    )
    .ok_or(DialError::Admission)?;
    if !super::app_auth::verify_ed25519(
        &relay_spki,
        super::app_auth::SERVER_AUTH_DOMAIN,
        &server_transcript,
        &sig,
    ) {
        return Err(DialError::Pin);
    }
    let root_fp = identity::fingerprint(root);
    let kind = presentation_kind.unwrap_or("");
    let client_transcript = super::app_auth::client_transcript(
        &client_nonce,
        &server_nonce,
        &relay_spki,
        &root_fp,
        &super::app_auth::member_digest(credential),
        kind,
        authority_host,
        authority,
    )
    .ok_or(DialError::Admission)?;
    let mut msg = Vec::new();
    msg.extend_from_slice(super::app_auth::CLIENT_AUTH_DOMAIN);
    msg.push(0);
    msg.extend_from_slice(&client_transcript);
    let auth_sig = device.sign(&msg).map_err(|_| DialError::Admission)?;
    let mut hello = serde_json::json!({
        "type": "relay_hello",
        "v": VERSION,
        "root": root_fp,
        "member": base64_encode(credential),
        "authority": authority,
        "auth_sig": base64_encode(&auth_sig),
    });
    if let Some(kind) = presentation_kind {
        hello["presentation_kind"] = serde_json::json!(kind);
    }
    ws.send(super::wire::frame(&hello).ok_or(DialError::Admission)?)
        .await
        .map_err(|_| DialError::Transport)?;
    Ok(root_fp)
}

#[allow(clippy::too_many_arguments)]
async fn app_authenticated(
    ws: &mut MeshStream,
    pin: [u8; 32],
    root: &[u8],
    device: &DeviceIdentity,
    credential: &[u8],
    authority: bool,
    authority_host: &str,
    presentation_kind: Option<&str>,
) -> Result<(), DialError> {
    let root_fp = app_auth_hello(
        ws,
        pin,
        root,
        device,
        credential,
        authority,
        authority_host,
        presentation_kind,
    )
    .await?;
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Ready {
        #[serde(rename = "type")]
        kind: String,
        v: u8,
        root: String,
        device: String,
    }
    let Ready {
        kind,
        v,
        root: admitted_root,
        device: admitted_device,
    } = read(ws).await.map_err(|_| DialError::Admission)?;
    if kind != "relay_ready"
        || v != VERSION
        || admitted_root != root_fp
        || admitted_device != identity::fingerprint(device.spki())
    {
        return Err(DialError::Admission);
    }
    Ok(())
}

async fn read<T: serde::de::DeserializeOwned>(ws: &mut MeshStream) -> Result<T, Invalid> {
    serde_json::from_str(&text(ws).await?).map_err(|_| Invalid)
}

async fn text(ws: &mut MeshStream) -> Result<tokio_tungstenite::tungstenite::Utf8Bytes, Invalid> {
    loop {
        match ws.next().await {
            Some(Ok(Message::Text(text))) => return Ok(text),
            Some(Ok(Message::Ping(_))) => ws.flush().await.map_err(|_| Invalid)?,
            Some(Ok(Message::Pong(_))) => {}
            _ => return Err(Invalid),
        }
    }
}

fn validate_outcome(request: &Request, outcome: &Outcome) -> bool {
    // Unchanged answers only a request that holds a revision.
    let unchanged = matches!(
        (request, outcome),
        (Request::List { revision: Some(held), .. }, Outcome::ListUnchanged {})
            if !held.is_empty()
    );
    let expected = matches!(
        (request, outcome),
        (Request::List { .. }, Outcome::List { .. })
            | (Request::Snapshot { .. }, Outcome::Snapshot { .. })
            | (Request::Send { .. }, Outcome::Accepted { .. })
            | (Request::Receipt { .. }, Outcome::ReceiptAck { .. })
            | (Request::AuthorityReply { .. }, Outcome::AuthorityAck {})
            | (Request::Flow { .. }, Outcome::FlowAck {})
            | (
                Request::PlaintextEndpointSubmit { .. },
                Outcome::EndpointQueued { .. }
            )
            | (
                Request::EndpointClaim { .. },
                Outcome::EndpointClaimed { .. }
            )
            | (Request::EndpointFinish { .. }, Outcome::EndpointFinished {})
            | (
                Request::EndpointStatus { .. },
                Outcome::EndpointState { .. }
            )
    );
    let accepted_error =
        matches!(outcome, Outcome::Error { .. }) && !matches!(request, Request::EndpointFinish { .. });
    if !(accepted_error || expected || unchanged)
        || matches!(outcome, Outcome::Accepted { status, .. } if !matches!(status.as_str(), "queued" | "accepted"))
    {
        return false;
    }
    if let Outcome::ReceiptAck { message_id, status } = outcome {
        if !matches!(request, Request::Receipt { message_id: expected_id, status: expected_status, .. }
            if expected_id == message_id && expected_status == status)
        {
            return false;
        }
    }
    true
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn build_ohttp_http_client(https_only: bool) -> Result<reqwest::Client, DialError> {
    crate::intercom::config::http_client()
        .https_only(https_only)
        .timeout(OHTTP_REQUEST_TIME)
        .build()
        .map_err(|_| DialError::Transport)
}

fn origin_parts(url: &reqwest::Url) -> Result<(String, String, String), DialError> {
    let scheme = url.scheme().to_string();
    let host = url.host_str().ok_or(DialError::Transport)?;
    let authority = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    let gateway = format!("{scheme}://{authority}{}", http_api::OHTTP_KEYS_PATH);
    Ok((scheme, authority, gateway))
}

async fn fetch_key_config(http: &reqwest::Client, gateway_url: &str) -> Result<KeyConfig, DialError> {
    let resp = http
        .get(gateway_url)
        .header(reqwest::header::ACCEPT, http_api::CT_OHTTP_KEYS)
        .send()
        .await
        .map_err(|_| DialError::Transport)?;
    if !resp.status().is_success() {
        return Err(DialError::Transport);
    }
    let bytes = resp.bytes().await.map_err(|_| DialError::Transport)?;
    let configs = KeyConfig::parse_key_configs(&bytes).map_err(|_| DialError::Transport)?;
    configs
        .into_iter()
        .find(|c| c.preferred_suite().is_some())
        .ok_or(DialError::Transport)
}

async fn get_cached_key_config(
    http: &reqwest::Client,
    cache: &AsyncMutex<Option<KeyConfig>>,
    gateway_url: &str,
    force_refresh: bool,
) -> Result<KeyConfig, DialError> {
    let mut guard = cache.lock().await;
    if !force_refresh {
        if let Some(cfg) = guard.as_ref() {
            return Ok(cfg.clone());
        }
    }
    let cfg = fetch_key_config(http, gateway_url).await?;
    *guard = Some(cfg.clone());
    Ok(cfg)
}

#[allow(clippy::too_many_arguments)]
fn build_signed_bhttp_request(
    scheme: &str,
    authority_host: &str,
    path: &str,
    pin: [u8; 32],
    root_fp: &str,
    device: &DeviceIdentity,
    credential: &[u8],
    body: &[u8],
    presentation_kind: &str,
    authority: bool,
    lease: &str,
) -> Result<([u8; http_auth::NONCE_LEN], Vec<u8>), DialError> {
    let ts_ms = now_ms();
    let nonce = http_auth::random_nonce().map_err(|_| DialError::Transport)?;
    let sig = http_auth::sign_request(
        device,
        &pin,
        "POST",
        path,
        root_fp,
        credential,
        ts_ms,
        &nonce,
        body,
        presentation_kind,
        authority,
        lease,
    )
    .map_err(|_| DialError::Transport)?;
    let mut headers = vec![
        bhttp::Field {
            name: "content-type".into(),
            value: b"application/json".to_vec(),
        },
        bhttp::Field {
            name: http_api::HDR_ROOT.as_str().into(),
            value: root_fp.as_bytes().to_vec(),
        },
        bhttp::Field {
            name: http_api::HDR_MEMBER.as_str().into(),
            value: http_auth::encode_b64(credential).into_bytes(),
        },
        bhttp::Field {
            name: http_api::HDR_TS.as_str().into(),
            value: ts_ms.to_string().into_bytes(),
        },
        bhttp::Field {
            name: http_api::HDR_NONCE.as_str().into(),
            value: http_auth::encode_b64(&nonce).into_bytes(),
        },
        bhttp::Field {
            name: http_api::HDR_CLIENT_SIG.as_str().into(),
            value: http_auth::encode_b64(&sig).into_bytes(),
        },
    ];
    if !presentation_kind.is_empty() {
        headers.push(bhttp::Field {
            name: http_api::HDR_PRESENTATION_KIND.as_str().into(),
            value: presentation_kind.as_bytes().to_vec(),
        });
    }
    if authority {
        headers.push(bhttp::Field {
            name: http_api::HDR_AUTHORITY.as_str().into(),
            value: b"true".to_vec(),
        });
    }
    if !lease.is_empty() {
        headers.push(bhttp::Field {
            name: http_api::HDR_LEASE.as_str().into(),
            value: lease.as_bytes().to_vec(),
        });
    }
    let req = bhttp::BhttpRequest {
        method: "POST".into(),
        scheme: scheme.to_string(),
        authority: authority_host.to_string(),
        path: path.to_string(),
        headers,
        content: body.to_vec(),
    };
    let encoded = bhttp::encode_request(&req).map_err(|_| DialError::Transport)?;
    Ok((nonce, encoded))
}

fn find_bhttp_header<'a>(headers: &'a [bhttp::Field], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|f| f.name.eq_ignore_ascii_case(name))
        .and_then(|f| std::str::from_utf8(&f.value).ok())
}

#[allow(clippy::too_many_arguments)]
async fn ohttp_signed_post_raw(
    http: &reqwest::Client,
    keys: &AsyncMutex<Option<KeyConfig>>,
    gateway_url: &str,
    ohttp_relay: &str,
    origin_scheme: &str,
    origin_authority: &str,
    pin: [u8; 32],
    root_fp: &str,
    device: &DeviceIdentity,
    credential: &[u8],
    path: &str,
    body: &[u8],
    presentation_kind: &str,
    authority: bool,
    lease: &str,
) -> Result<bhttp::BhttpResponse, DialError> {
    let mut refreshed = false;
    loop {
        let key_cfg = get_cached_key_config(http, keys, gateway_url, refreshed).await?;
        let (nonce, bhttp_bytes) = build_signed_bhttp_request(
            origin_scheme,
            origin_authority,
            path,
            pin,
            root_fp,
            device,
            credential,
            body,
            presentation_kind,
            authority,
            lease,
        )?;
        let (enc_req, exchange) =
            rfc9458::ClientExchange::encapsulate(&key_cfg, &bhttp_bytes)
                .map_err(|_| DialError::Transport)?;
        let resp = http
            .post(ohttp_relay)
            .header(reqwest::header::CONTENT_TYPE, http_api::CT_OHTTP_REQ)
            .timeout(OHTTP_REQUEST_TIME + transfer_time(enc_req.len()))
            .body(enc_req)
            .send()
            .await
            .map_err(|_| DialError::Transport)?;
        let status = resp.status();
        if status == reqwest::StatusCode::BAD_REQUEST && !refreshed {
            refreshed = true;
            continue;
        }
        // Whatever a hop says about itself, such as an unpaid or unauthorized
        // OHTTP relay, it is no verdict of our relay on this device.
        if !status.is_success() {
            return Err(DialError::Transport);
        }
        let enc_resp = resp.bytes().await.map_err(|_| DialError::Transport)?;
        let plain_resp = exchange
            .open_response(&enc_resp)
            .map_err(|_| DialError::Transport)?;
        let bhttp_resp = bhttp::decode_response(&plain_resp).map_err(|_| DialError::Transport)?;
        if !verify_origin_response(&bhttp_resp, pin, &nonce)? {
            return Err(DialError::Transport);
        }
        return Ok(bhttp_resp);
    }
}

/// `Ok(true)` if our relay signed this response, `Ok(false)` for an unsigned
/// error, which any hop or gateway can produce.
fn verify_origin_response(
    bhttp_resp: &bhttp::BhttpResponse,
    pin: [u8; 32],
    nonce: &[u8; http_auth::NONCE_LEN],
) -> Result<bool, DialError> {
    let spki_hdr = find_bhttp_header(&bhttp_resp.headers, http_api::HDR_SPKI.as_str());
    let sig_hdr = find_bhttp_header(&bhttp_resp.headers, http_api::HDR_RELAY_SIG.as_str());
    if bhttp_resp.status != 200 && spki_hdr.is_none() && sig_hdr.is_none() {
        return Ok(false);
    }
    let spki_b64 = spki_hdr.ok_or(DialError::Pin)?;
    let sig_b64 = sig_hdr.ok_or(DialError::Pin)?;
    let relay_spki = http_auth::decode_b64(spki_b64).ok_or(DialError::Pin)?;
    if !super::app_auth::pin_matches(&relay_spki, pin) {
        return Err(DialError::Pin);
    }
    let sig = http_auth::decode_b64(sig_b64).ok_or(DialError::Pin)?;
    if !http_auth::verify_response(
        &relay_spki,
        nonce,
        bhttp_resp.status,
        &bhttp_resp.content,
        &sig,
    ) {
        return Err(DialError::Pin);
    }
    Ok(true)
}

/// Deliveries received but not settled yet. HTTP confirms items as fast as they
/// arrive, so without this a backlog would overflow the manager's lanes, which
/// only a WebSocket's slower pace avoids.
#[derive(Clone, Default)]
struct Inflow(Arc<SyncMutex<InflowState>>, Arc<Notify>);

struct SentFlow {
    paused: Vec<String>,
    deliveries: u64,
    bytes: u64,
}

#[derive(Default)]
struct InflowState {
    total: Window,
    sessions: HashMap<String, Window>,
}

/// Keeps one delivery counted until its consumer drops this.
#[derive(Default)]
pub(crate) struct Slot(Option<(Inflow, String, usize)>);

impl Drop for Slot {
    fn drop(&mut self) {
        let Some((inflow, session, bytes)) = self.0.take() else {
            return;
        };
        let mut state = inflow.0.lock().unwrap();
        state.total.items -= 1;
        state.total.bytes -= bytes;
        if let Some(entry) = state.sessions.get_mut(&session) {
            entry.items -= 1;
            entry.bytes -= bytes;
            if entry.items == 0 {
                state.sessions.remove(&session);
            }
        }
        drop(state);
        inflow.1.notify_one();
    }
}

impl Inflow {
    fn track(&self, push: Push) -> (Push, Slot) {
        let Push::Deliver(deliver) = &push else {
            return (push, Slot::default());
        };
        let session = deliver.routing.to_session.clone();
        let bytes = serde_json::to_vec(deliver).map_or(0, |bytes| bytes.len());
        (push, self.count(session, bytes))
    }

    fn count(&self, session: String, bytes: usize) -> Slot {
        let mut state = self.0.lock().unwrap();
        state.total.items += 1;
        state.total.bytes += bytes;
        let entry = state.sessions.entry(session.clone()).or_default();
        entry.items += 1;
        entry.bytes += bytes;
        drop(state);
        Slot(Some((self.clone(), session, bytes)))
    }

    /// Deliveries the next receive may carry, and the sessions to leave out.
    fn window(&self) -> (usize, Vec<String>) {
        let state = self.0.lock().unwrap();
        let half = Window {
            items: delivery::DELIVERY_ITEMS / 2,
            bytes: delivery::DELIVERY_BYTES / 2,
        };
        let (limit, deliveries) = if state.total.reached(half) {
            (TIGHT_SESSION_WINDOW, TIGHT_RECEIVE_WINDOW)
        } else {
            (SESSION_WINDOW, RECEIVE_WINDOW)
        };
        let full = state.total.reached(TOTAL_WINDOW) || state.sessions.len() >= TOTAL_SESSIONS;
        let mut paused: Vec<_> = state
            .sessions
            .iter()
            .filter(|(_, used)| used.reached(limit))
            .collect();
        // At most 48 sessions can reach the normal window within the total, so
        // those always fit into the list.
        paused.sort_by_key(|(_, used)| std::cmp::Reverse(used.pressure()));
        paused.truncate(http_api::MAX_PAUSED);
        let paused = paused.into_iter().map(|(id, _)| id.clone()).collect();
        (if full { 0 } else { deliveries }, paused)
    }
}

/// The window of a receive and how long it may wait with it.
fn receive_window(ctx: &OhttpCtx, longest: Duration) -> (Option<usize>, Vec<String>, Option<u64>) {
    let (max_deliveries, paused) = ctx.inflow.window();
    let wait = if max_deliveries == 0 || !paused.is_empty() {
        PAUSED_WAIT
    } else {
        longest
    };
    (Some(max_deliveries), paused, Some(wait.as_millis() as u64))
}

impl OhttpCtx {
    async fn signed_post(
        &self,
        path: &str,
        body: &[u8],
        presentation_kind: &str,
        authority: bool,
    ) -> Result<bhttp::BhttpResponse, DialError> {
        ohttp_signed_post_raw(
            &self.http,
            &self.keys,
            &self.ohttp_gateway,
            &self.ohttp_relay,
            &self.origin_scheme,
            &self.origin_authority,
            self.pin,
            &self.root_fp,
            &self.device,
            &self.credential,
            path,
            body,
            presentation_kind,
            authority,
            &self.lease,
        )
        .await
    }

    fn drain_acks(&self) -> Vec<String> {
        let mut guard = self.pending_acks.lock().unwrap();
        std::mem::take(&mut *guard)
    }

    fn requeue_acks(&self, acks: Vec<String>) {
        if acks.is_empty() {
            return;
        }
        let mut guard = self.pending_acks.lock().unwrap();
        for ack in acks {
            if guard.len() >= OHTTP_MAX_PENDING_ACKS {
                break;
            }
            if !guard.contains(&ack) {
                guard.push(ack);
            }
        }
    }

    fn enqueue_ack(&self, ack: String) {
        let mut guard = self.pending_acks.lock().unwrap();
        if guard.len() < OHTTP_MAX_PENDING_ACKS && !guard.contains(&ack) {
            guard.push(ack);
        }
    }
}

enum StreamCycleError {
    Retry(Duration),
    /// This session is over; the supervisor must dial again.
    Closed,
}

/// What one receive attempt learned, whatever its result.
#[derive(Default)]
struct ReceiveProgress {
    /// Set if something between us and the relay answered, or held the request
    /// until our own timeout, without a word from the relay.
    failure: Option<StreamFailure>,
    /// The relay itself answered with a signed response or frame.
    relay_signed: bool,
    /// The relay accepted the receive, which applies its acks first. Refusals
    /// such as `429` and `503` are signed too, but come before that.
    acks_applied: bool,
}

impl ReceiveProgress {
    fn accepted(&mut self) {
        self.relay_signed = true;
        self.acks_applied = true;
    }
}

/// What a failed stream says about the path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamFailure {
    /// The path does not know chunked OHTTP.
    Never,
    /// Probably not supported, but a hop may also be misconfigured for a moment.
    Unsupported,
    /// Overload, a restart or a timeout. A hop that cannot stream may answer
    /// this way too, but then it does not stop.
    Transient,
}

impl StreamFailure {
    fn of(status: u16) -> Self {
        match status {
            415 | 501 => Self::Never,
            408 | 425 | 429 | 500..=599 => Self::Transient,
            _ => Self::Unsupported,
        }
    }
}

/// Chooses between streaming and polling. `chunked` and `poll` never change.
///
/// | `auto` mode, trigger | Next receive |
/// |---|---|
/// | the relay answers a stream, even with a refusal | stream |
/// | `415`, `501` | poll |
/// | second refusal such as `400`, `404`, `405`, `422` | poll |
/// | `429`, `5xx`, timeout or broken reply | short stream |
/// | the same for 5 s, or for 15 s and twice if streaming has worked | poll |
/// | no answer at all | unchanged |
/// | polling for 5 minutes, doubling up to an hour | short stream |
/// | that one fails in any way | poll |
struct StreamPolicy {
    auto: bool,
    poll: bool,
    proven: bool,
    /// This stream is a trial while polling.
    probing: bool,
    unsupported: u32,
    transient: u32,
    failing_since: Option<Instant>,
    probe_at: Option<Instant>,
    probe_after: Duration,
}

/// The kind of receive to send next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReceiveKind {
    Stream,
    ShortStream,
    Poll,
}

impl StreamPolicy {
    fn new(streaming_mode: &str) -> Self {
        Self {
            auto: streaming_mode == "auto",
            poll: streaming_mode == "poll",
            proven: false,
            probing: false,
            unsupported: 0,
            transient: 0,
            failing_since: None,
            probe_at: None,
            probe_after: STREAM_PROBE_AFTER,
        }
    }

    fn next(&mut self, now: Instant) -> ReceiveKind {
        self.probing = self.poll && self.probe_at.is_some_and(|at| now >= at);
        if self.probing || (self.auto && !self.poll && self.failing_since.is_some()) {
            ReceiveKind::ShortStream
        } else if self.poll {
            ReceiveKind::Poll
        } else {
            ReceiveKind::Stream
        }
    }

    /// Takes in how a stream that began at `started` went. True if the next
    /// receive should be a poll without further delay.
    fn streamed(&mut self, progress: &ReceiveProgress, started: Instant, now: Instant) -> bool {
        if !self.auto {
            return false;
        }
        if progress.relay_signed {
            *self = Self {
                proven: true,
                ..Self::new("auto")
            };
            return false;
        }
        let give_up = match progress.failure {
            None => false,
            Some(StreamFailure::Never) => true,
            Some(StreamFailure::Unsupported) => {
                self.unsupported += 1;
                self.unsupported >= UNSUPPORTED_LIMIT
            }
            Some(StreamFailure::Transient) => {
                self.transient += 1;
                let lasted = now - *self.failing_since.get_or_insert(started);
                if self.proven {
                    lasted >= PROVEN_STREAM_PATIENCE && self.transient >= 2
                } else {
                    lasted >= NEW_STREAM_PATIENCE
                }
            }
        };
        if !give_up && !self.probing {
            return false;
        }
        let probe_after = self.probe_after;
        *self = Self {
            poll: true,
            proven: self.proven,
            probe_at: Some(now + probe_after),
            probe_after: (probe_after * 2).min(STREAM_PROBE_AFTER_MAX),
            ..Self::new("auto")
        };
        true
    }
}

async fn ohttp_receive_loop(
    ctx: OhttpCtx,
    streaming_mode: String,
    events_tx: mpsc::Sender<(Push, Slot)>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let mut policy = StreamPolicy::new(&streaming_mode);
    let mut backoff = Duration::from_millis(250);
    let mut last_ok = Instant::now();
    while !*stop_rx.borrow() && !events_tx.is_closed() {
        let acks = ctx.drain_acks();
        let mut progress = ReceiveProgress::default();
        let started = Instant::now();
        let kind = policy.next(started);
        let outcome = if kind == ReceiveKind::Poll {
            ohttp_poll_once(&ctx, &acks, &mut progress, &events_tx, &mut stop_rx).await
        } else {
            let short = kind == ReceiveKind::ShortStream;
            ohttp_stream_once(&ctx, &acks, short, &mut progress, &events_tx, &mut stop_rx).await
        };
        if progress.acks_applied {
            last_ok = Instant::now();
        } else {
            // Confirming twice is harmless, losing a confirmation is not.
            ctx.requeue_acks(acks);
        }
        if kind != ReceiveKind::Poll {
            let fall_back = policy.streamed(&progress, started, Instant::now());
            if fall_back {
                *ctx.active_label.lock().unwrap() = "ohttp-poll";
            } else if progress.relay_signed {
                *ctx.active_label.lock().unwrap() = "ohttp-chunked";
            }
            if fall_back && !matches!(outcome, Err(StreamCycleError::Closed)) {
                backoff = Duration::from_millis(250);
                continue;
            }
        }
        match outcome {
            Ok(()) => backoff = Duration::from_millis(250),
            Err(StreamCycleError::Closed) => break,
            Err(StreamCycleError::Retry(wait)) => {
                if last_ok.elapsed() >= SESSION_SILENCE {
                    break;
                }
                let delay = wait.max(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(10));
                tokio::select! {
                    biased;
                    _ = stop_rx.changed() => break,
                    _ = tokio::time::sleep(delay) => {},
                }
            }
        }
    }
}

/// Classifies a non-200 receive reply. Unsigned replies come from a gateway and
/// prove nothing about this session.
fn receive_refusal(status: u16, signed: bool, progress: &mut ReceiveProgress) -> StreamCycleError {
    progress.relay_signed = signed;
    progress.failure = (!signed).then(|| StreamFailure::of(status));
    match status {
        401 | 403 | 409 if signed => StreamCycleError::Closed,
        _ => StreamCycleError::Retry(Duration::from_secs(1)),
    }
}

async fn ohttp_poll_once(
    ctx: &OhttpCtx,
    acks: &[String],
    progress: &mut ReceiveProgress,
    events_tx: &mpsc::Sender<(Push, Slot)>,
    stop_rx: &mut watch::Receiver<bool>,
) -> Result<(), StreamCycleError> {
    let (max_deliveries, paused, wait_ms) = receive_window(ctx, http_api::POLL_MAX_WAIT);
    let req_body = serde_json::to_vec(&http_api::PollRequest {
        acks: acks.to_vec(),
        max_items: Some(32),
        wait_ms,
        max_deliveries,
        paused,
    })
    .map_err(|_| StreamCycleError::Retry(Duration::from_secs(1)))?;
    let resp = tokio::select! {
        biased;
        _ = stop_rx.changed() => return Err(StreamCycleError::Closed),
        r = ctx.signed_post(http_api::POLL_PATH, &req_body, "", ctx.authority) => match r {
            Ok(resp) => resp,
            Err(DialError::Pin) => return Err(StreamCycleError::Closed),
            Err(_) => return Err(StreamCycleError::Retry(Duration::from_millis(500))),
        },
    };
    if resp.status != 200 {
        return Err(receive_refusal(resp.status, true, progress));
    }
    let parsed: http_api::PollResponse = serde_json::from_slice(&resp.content)
        .map_err(|_| StreamCycleError::Retry(Duration::from_secs(1)))?;
    progress.accepted();
    for item in parsed.items {
        if let Some(ack_id) = item.ack_id {
            ctx.enqueue_ack(ack_id);
        }
        if events_tx.send(ctx.inflow.track(item.push)).await.is_err() {
            return Err(StreamCycleError::Closed);
        }
    }
    Ok(())
}

async fn ohttp_stream_once(
    ctx: &OhttpCtx,
    acks: &[String],
    short: bool,
    progress: &mut ReceiveProgress,
    events_tx: &mpsc::Sender<(Push, Slot)>,
    stop_rx: &mut watch::Receiver<bool>,
) -> Result<(), StreamCycleError> {
    let retry = || StreamCycleError::Retry(Duration::from_secs(1));
    let longest = if short {
        SHORT_STREAM_WAIT
    } else {
        http_api::STREAM_MAX_WAIT
    };
    let (max_deliveries, paused, wait_ms) = receive_window(ctx, longest);
    let req_body = serde_json::to_vec(&http_api::StreamRequest {
        acks: acks.to_vec(),
        wait_ms,
        max_deliveries,
        paused,
    })
    .map_err(|_| retry())?;
    let mut refreshed = false;
    let (nonce, client, mut resp) = loop {
        let key_cfg = get_cached_key_config(&ctx.http, &ctx.keys, &ctx.ohttp_gateway, refreshed)
            .await
            .map_err(|_| retry())?;
        let (nonce, bhttp_bytes) = build_signed_bhttp_request(
            &ctx.origin_scheme,
            &ctx.origin_authority,
            http_api::STREAM_PATH,
            ctx.pin,
            &ctx.root_fp,
            &ctx.device,
            &ctx.credential,
            &req_body,
            "",
            ctx.authority,
            &ctx.lease,
        )
        .map_err(|_| retry())?;
        let (enc_req, client) =
            chunked::encapsulate_chunked_request(&key_cfg, &bhttp_bytes).map_err(|_| retry())?;
        let mut request = ctx
            .http
            .post(&ctx.ohttp_relay)
            .header(reqwest::header::CONTENT_TYPE, http_api::CT_OHTTP_CHUNKED_REQ)
            .body(enc_req);
        if short {
            request = request.timeout(SHORT_STREAM_TIME);
        }
        let resp = tokio::select! {
            biased;
            _ = stop_rx.changed() => return Err(StreamCycleError::Closed),
            r = request.send() => r.map_err(|error| {
                progress.failure = (error.is_timeout() && !error.is_connect())
                    .then_some(StreamFailure::Transient);
                StreamCycleError::Retry(Duration::from_millis(500))
            })?,
        };
        let status = resp.status();
        if status == reqwest::StatusCode::BAD_REQUEST && !refreshed {
            refreshed = true;
            continue;
        }
        if !status.is_success() {
            progress.failure = Some(StreamFailure::of(status.as_u16()));
            return Err(retry());
        }
        // Unless the relay's signature turns up.
        progress.failure = Some(StreamFailure::Transient);
        break (nonce, client, resp);
    };

    let broken = || StreamCycleError::Retry(Duration::from_millis(500));
    let mut reader = client.response_reader();
    let mut body = StreamBody::Unknown;
    let mut frames = FrameReader {
        ctx,
        nonce,
        line_buf: Vec::new(),
        expected_seq: 0,
        saw_eof: false,
    };
    loop {
        let next = tokio::select! {
            biased;
            _ = stop_rx.changed() => return Err(StreamCycleError::Closed),
            chunk = resp.chunk() => chunk,
        };
        let Some(chunk) = next.map_err(|_| broken())? else {
            break;
        };
        let plain = reader.feed(&chunk).map_err(|_| broken())?;
        body.feed(&plain, &mut frames, progress, events_tx).await?;
    }
    let tail = reader.finish().map_err(|_| broken())?;
    body.feed(&tail, &mut frames, progress, events_tx).await?;
    // A gateway that buffers the relay's reply re-frames it as one known-length
    // response; the whole body is signed in that case. So is a refusal, however
    // it is framed.
    if let Some(reply) = body.into_whole_reply()? {
        let signed = verify_origin_response(&reply, ctx.pin, &nonce)
            .map_err(|_| StreamCycleError::Closed)?;
        if reply.status != 200 {
            return Err(receive_refusal(reply.status, signed, progress));
        }
        progress.accepted();
        let spki = find_bhttp_header(&reply.headers, http_api::HDR_SPKI.as_str())
            .and_then(http_auth::decode_b64)
            .ok_or(StreamCycleError::Closed)?;
        frames
            .feed(&spki, &reply.content, progress, events_tx)
            .await?;
    }
    if !frames.saw_eof {
        return Err(StreamCycleError::Retry(Duration::from_millis(250)));
    }
    Ok(())
}

/// The inner Binary HTTP response of a chunked reply, by framing.
enum StreamBody {
    Unknown,
    Known(Vec<u8>),
    Indeterminate {
        decoder: Box<bhttp::IndetResponseDecoder>,
        relay_spki: Option<Vec<u8>>,
        /// Content of a refusal, to verify once it is complete.
        refusal: Vec<u8>,
    },
}

/// The relay's own refusals have no content at all.
const MAX_REFUSAL: usize = 64 * 1024;

impl StreamBody {
    /// What is signed as a whole instead of frame by frame.
    fn into_whole_reply(self) -> Result<Option<bhttp::BhttpResponse>, StreamCycleError> {
        let broken = || StreamCycleError::Retry(Duration::from_millis(500));
        match self {
            Self::Known(buf) => bhttp::decode_response(&buf).map(Some).map_err(|_| broken()),
            Self::Indeterminate {
                decoder, refusal, ..
            } if decoder.headers_ready() && decoder.status != 200 => {
                // A cut reply must not look like one with a bad signature.
                if !decoder.is_complete() {
                    return Err(broken());
                }
                Ok(Some(bhttp::BhttpResponse {
                    status: decoder.status,
                    headers: decoder.headers,
                    content: refusal,
                }))
            }
            Self::Indeterminate { .. } | Self::Unknown => Ok(None),
        }
    }

    async fn feed(
        &mut self,
        plain: &[u8],
        frames: &mut FrameReader<'_>,
        progress: &mut ReceiveProgress,
        events_tx: &mpsc::Sender<(Push, Slot)>,
    ) -> Result<(), StreamCycleError> {
        let Some(framing) = plain.first() else {
            return Ok(());
        };
        if matches!(self, Self::Unknown) {
            *self = if *framing == 3 {
                Self::Indeterminate {
                    decoder: Box::new(bhttp::IndetResponseDecoder::new()),
                    relay_spki: None,
                    refusal: Vec::new(),
                }
            } else {
                Self::Known(Vec::new())
            };
        }
        let (decoder, relay_spki, refusal) = match self {
            Self::Unknown => return Ok(()),
            Self::Known(buf) => {
                buf.extend_from_slice(plain);
                return Ok(());
            }
            Self::Indeterminate {
                decoder,
                relay_spki,
                refusal,
            } => (decoder, relay_spki, refusal),
        };
        let emitted = decoder
            .feed(plain)
            .map_err(|_| StreamCycleError::Retry(Duration::from_millis(500)))?;
        if decoder.headers_ready() && decoder.status != 200 {
            for part in emitted {
                if refusal.len() + part.len() > MAX_REFUSAL {
                    return Err(StreamCycleError::Retry(Duration::from_secs(1)));
                }
                refusal.extend_from_slice(&part);
            }
            return Ok(());
        }
        if decoder.headers_ready() && relay_spki.is_none() {
            let spki = find_bhttp_header(&decoder.headers, http_api::HDR_SPKI.as_str())
                .and_then(http_auth::decode_b64)
                .filter(|spki| super::app_auth::pin_matches(spki, frames.ctx.pin))
                .ok_or(StreamCycleError::Closed)?;
            *relay_spki = Some(spki);
        }
        let Some(spki) = relay_spki.as_deref() else {
            return Ok(());
        };
        for part in emitted {
            frames.feed(spki, &part, progress, events_tx).await?;
        }
        Ok(())
    }
}

/// Verifies and dispatches the signed NDJSON frames of one stream response.
struct FrameReader<'a> {
    ctx: &'a OhttpCtx,
    nonce: [u8; http_auth::NONCE_LEN],
    line_buf: Vec<u8>,
    expected_seq: u64,
    saw_eof: bool,
}

impl FrameReader<'_> {
    async fn feed(
        &mut self,
        spki: &[u8],
        bytes: &[u8],
        progress: &mut ReceiveProgress,
        events_tx: &mpsc::Sender<(Push, Slot)>,
    ) -> Result<(), StreamCycleError> {
        let broken = || StreamCycleError::Retry(Duration::from_millis(500));
        self.line_buf.extend_from_slice(bytes);
        while let Some(pos) = self.line_buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.line_buf.drain(..=pos).collect();
            let trimmed = &line[..line.len() - 1];
            if trimmed.is_empty() {
                continue;
            }
            let frame = serde_json::from_slice(trimmed).map_err(|_| broken())?;
            let (seq, sig, signable) = match &frame {
                http_api::StreamFrame::Item {
                    seq,
                    ack_id,
                    push,
                    sig,
                } => (
                    *seq,
                    sig,
                    http_api::stream_item_signing_bytes(*seq, ack_id, push),
                ),
                http_api::StreamFrame::Eof { seq, sig } => {
                    (*seq, sig, http_api::stream_eof_signing_bytes(*seq))
                }
            };
            if seq != self.expected_seq {
                return Err(broken());
            }
            let sig = http_auth::decode_b64(sig).ok_or_else(broken)?;
            let signable = signable.map_err(|_| broken())?;
            if !http_auth::verify_stream_item(spki, &self.nonce, seq, &signable, &sig) {
                return Err(StreamCycleError::Closed);
            }
            progress.accepted();
            match frame {
                http_api::StreamFrame::Item { ack_id, push, .. } => {
                    self.expected_seq += 1;
                    if let Some(ack_id) = ack_id {
                        self.ctx.enqueue_ack(ack_id);
                    }
                    let event = self.ctx.inflow.track(*push);
                    if events_tx.send(event).await.is_err() {
                        return Err(StreamCycleError::Closed);
                    }
                }
                http_api::StreamFrame::Eof { .. } => self.saw_eof = true,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod receive_tests {
    use super::*;

    #[test]
    fn a_refused_receive_keeps_its_acks_for_the_next_one() {
        for (status, signed, ends_session) in [
            (425, true, false),
            (429, true, false),
            (503, true, false),
            (409, true, true),
            (409, false, false),
        ] {
            let mut progress = ReceiveProgress::default();
            let refusal = receive_refusal(status, signed, &mut progress);
            assert_eq!(progress.relay_signed, signed);
            assert!(!progress.acks_applied, "{status} lost its acks");
            assert_eq!(matches!(refusal, StreamCycleError::Closed), ends_session);
        }
    }

    /// Feeds streams that fail until `auto` polls, pausing as the receive loop
    /// does. Returns after how long and how many streams that was.
    fn until_poll(
        policy: &mut StreamPolicy,
        failure: StreamFailure,
        takes: Duration,
    ) -> Option<(Duration, u32)> {
        let begin = Instant::now();
        let mut now = begin;
        let mut backoff = Duration::from_millis(250);
        for attempt in 1..20 {
            let kind = policy.next(now);
            assert_ne!(kind, ReceiveKind::Poll);
            let started = now;
            now += match kind {
                ReceiveKind::ShortStream => takes.min(SHORT_STREAM_TIME),
                _ => takes,
            };
            let progress = ReceiveProgress {
                failure: Some(failure),
                ..Default::default()
            };
            if policy.streamed(&progress, started, now) {
                assert_eq!(policy.next(now), ReceiveKind::Poll);
                return Some((now - begin, attempt));
            }
            if now - begin >= SESSION_SILENCE {
                return None;
            }
            now += backoff.max(Duration::from_secs(1));
            backoff = (backoff * 2).min(Duration::from_secs(10));
        }
        None
    }

    fn signed() -> ReceiveProgress {
        ReceiveProgress {
            relay_signed: true,
            ..Default::default()
        }
    }

    fn failed(failure: StreamFailure) -> ReceiveProgress {
        ReceiveProgress {
            failure: Some(failure),
            ..Default::default()
        }
    }

    fn proven() -> StreamPolicy {
        let (mut policy, now) = (StreamPolicy::new("auto"), Instant::now());
        assert!(!policy.streamed(&signed(), now, now));
        policy
    }

    #[test]
    fn statuses_that_may_pass_differ_from_missing_support() {
        for (statuses, failure) in [
            (&[415, 501][..], StreamFailure::Never),
            (&[400, 403, 404, 405, 422], StreamFailure::Unsupported),
            (
                &[408, 429, 500, 502, 503, 504, 530],
                StreamFailure::Transient,
            ),
        ] {
            for status in statuses {
                assert_eq!(StreamFailure::of(*status), failure, "{status}");
            }
        }
    }

    #[test]
    fn missing_support_leads_to_polling_at_once() {
        let quick = Duration::from_millis(50);
        for make in [|| StreamPolicy::new("auto"), proven] {
            let never = until_poll(&mut make(), StreamFailure::Never, quick);
            assert_eq!(never.unwrap().1, 1);
            let unsupported = until_poll(&mut make(), StreamFailure::Unsupported, quick);
            assert_eq!(unsupported.unwrap().1, 2);
        }
    }

    #[test]
    fn errors_that_do_not_pass_lead_to_polling_before_the_session_ends() {
        let ms = Duration::from_millis;
        for (takes, new_limit, proven_limit) in [
            (ms(50), 7, 20),
            // An edge that gives up on requests it cannot stream.
            (ms(15_000), 15, 26),
            // One that swallows them until our own timeout.
            (ms(35_000), 35, 44),
        ] {
            let mut policy = StreamPolicy::new("auto");
            let (after, _) = until_poll(&mut policy, StreamFailure::Transient, takes).unwrap();
            assert!(after <= Duration::from_secs(new_limit), "{after:?}");
            let mut policy = proven();
            let (after, _) = until_poll(&mut policy, StreamFailure::Transient, takes).unwrap();
            assert!(after <= Duration::from_secs(proven_limit), "{after:?}");
            assert!(after >= PROVEN_STREAM_PATIENCE, "{after:?}");
        }
    }

    #[test]
    fn a_short_outage_does_not_end_streaming() {
        let second = Duration::from_secs(1);
        for (mut policy, seconds) in [(StreamPolicy::new("auto"), 4), (proven(), 14)] {
            let begin = Instant::now();
            for at in 0..seconds {
                let started = begin + second * at;
                let progress = failed(StreamFailure::Transient);
                assert!(!policy.streamed(&progress, started, started));
            }
            let now = begin + second * seconds;
            assert_eq!(policy.next(now), ReceiveKind::ShortStream);
            assert!(!policy.streamed(&signed(), now, now));
            assert_eq!(policy.next(now), ReceiveKind::Stream);
            // The next outage counts from its own beginning.
            let later = now + second * 60;
            let progress = failed(StreamFailure::Transient);
            assert!(!policy.streamed(&progress, later, later));
        }
        // One connection that died silently is no reason either.
        let (mut policy, now) = (proven(), Instant::now());
        let progress = failed(StreamFailure::Transient);
        assert!(!policy.streamed(&progress, now, now + second * 35));
        assert_eq!(policy.next(now + second * 36), ReceiveKind::ShortStream);
    }

    #[test]
    fn polling_tries_to_stream_again_now_and_then() {
        let mut policy = StreamPolicy::new("auto");
        let mut now = Instant::now();
        assert!(policy.streamed(&failed(StreamFailure::Never), now, now));
        let mut wait = STREAM_PROBE_AFTER;
        for failure in [None, Some(StreamFailure::Transient)] {
            let almost = now + wait - Duration::from_millis(1);
            assert_eq!(policy.next(almost), ReceiveKind::Poll);
            now += wait;
            assert_eq!(policy.next(now), ReceiveKind::ShortStream);
            let progress = ReceiveProgress {
                failure,
                ..Default::default()
            };
            assert!(policy.streamed(&progress, now, now), "one trial only");
            wait *= 2;
        }
        now += wait;
        assert_eq!(policy.next(now), ReceiveKind::ShortStream);
        assert!(!policy.streamed(&signed(), now, now));
        assert_eq!(policy.next(now), ReceiveKind::Stream);
    }

    #[test]
    fn a_chosen_mode_is_kept() {
        let (now, late) = (Instant::now(), Instant::now() + STREAM_PROBE_AFTER_MAX * 2);
        let mut chunked = StreamPolicy::new("chunked");
        for _ in 0..5 {
            assert!(!chunked.streamed(&failed(StreamFailure::Never), now, late));
            assert_eq!(chunked.next(late), ReceiveKind::Stream);
        }
        assert_eq!(StreamPolicy::new("poll").next(late), ReceiveKind::Poll);
    }

    #[test]
    fn a_refusal_that_was_cut_short_is_not_judged() {
        let mut whole = bhttp::encode_indet_response_header(409, &[]).unwrap();
        let bare = whole.len();
        bhttp::encode_indet_chunk(&mut whole, b"details").unwrap();
        bhttp::encode_indet_end(&mut whole).unwrap();
        let reply = |bytes: &[u8]| {
            let mut decoder = Box::new(bhttp::IndetResponseDecoder::new());
            let refusal = decoder.feed(bytes).unwrap().concat();
            let relay_spki = None;
            StreamBody::Indeterminate {
                decoder,
                relay_spki,
                refusal,
            }
            .into_whole_reply()
        };
        for cut in bare + 1..whole.len() - 1 {
            assert!(matches!(
                reply(&whole[..cut]),
                Err(StreamCycleError::Retry(_))
            ));
        }
        for end in [whole.len() - 1, whole.len()] {
            let reply = reply(&whole[..end]).ok().flatten().unwrap();
            assert_eq!((reply.status, reply.content), (409, b"details".to_vec()));
        }
        // Empty sections at the end may be left out.
        assert!(matches!(reply(&whole[..bare]), Ok(Some(reply)) if reply.content.is_empty()));
    }
}

#[cfg(test)]
mod window_tests {
    use super::*;

    #[tokio::test]
    async fn flow_is_sent_again_when_only_the_paused_sessions_change() {
        let fixture = crate::relay::tests::Fixture::start().await;
        let mut client = Client::connect(
            fixture.addr,
            fixture.pin,
            fixture.mesh.authority.root_spki(),
            &fixture.mesh.device,
            fixture.mesh.credential.as_bytes(),
        )
        .await
        .unwrap();
        let paused = |client: &mut Client| match client.flow_update() {
            Some(Request::Flow { paused, .. }) => Some(paused),
            _ => None,
        };
        assert_eq!(paused(&mut client), Some(vec![]));
        assert_eq!(paused(&mut client), None);
        // Nothing more has been read, and the window stays as wide.
        let held: Vec<_> = (0..SESSION_WINDOW.items)
            .map(|_| client.inflow.count("pi/stuck".into(), 1))
            .collect();
        assert_eq!(paused(&mut client), Some(vec!["pi/stuck".into()]));
        drop(held);
        assert_eq!(paused(&mut client), Some(vec![]));
        fixture.stop().await;
    }
    use crate::intercom::delivery::{
        DELIVERY_BYTES, DELIVERY_ITEMS, DELIVERY_PER_TARGET, DELIVERY_TARGETS, DELIVERY_WORKERS,
    };

    /// Fills the window with sessions that never settle anything, the greedy
    /// way: each receive goes to one session for as long as that is allowed.
    /// Returns how many sessions got stuck before nothing more was accepted.
    fn stuck_sessions(size: usize) -> usize {
        let inflow = Inflow::default();
        let mut held: HashMap<String, Vec<Slot>> = HashMap::new();
        let mut current = 0;
        loop {
            let (deliveries, paused) = inflow.window();
            assert!(paused.len() <= http_api::MAX_PAUSED);
            if deliveries == 0 {
                return current;
            }
            let id = format!("pi/{current}");
            if paused.contains(&id) {
                current += 1;
                continue;
            }
            let fitting = (http_api::STREAM_BUDGET / size + 1).min(deliveries);
            let lane = held.entry(id.clone()).or_default();
            lane.extend((0..fitting).map(|_| inflow.count(id.clone(), size)));
            assert!(lane.len() <= DELIVERY_PER_TARGET);
            let total: usize = held.values().map(Vec::len).sum();
            assert!(total <= DELIVERY_ITEMS && total * size <= DELIVERY_BYTES);
        }
    }

    #[test]
    fn stuck_sessions_can_neither_overflow_the_lanes_nor_soon_block_them() {
        for (size, least) in [(300, 40), (16 * 1024, 9), (850 * 1024, 9)] {
            let stuck = stuck_sessions(size);
            assert!(stuck >= least, "{stuck} sessions of {size} byte messages");
        }
    }

    #[test]
    fn many_sessions_with_one_message_each_fit_the_lane_table() {
        let inflow = Inflow::default();
        let mut held = Vec::new();
        while inflow.window().0 > 0 {
            for _ in 0..inflow.window().0 {
                held.push(inflow.count(format!("pi/{}", held.len()), 300));
            }
        }
        assert!(held.len() + DELIVERY_WORKERS <= DELIVERY_TARGETS);
        assert!(held.len() >= DELIVERY_TARGETS / 2);
        held.clear();
        assert_eq!(inflow.window(), (RECEIVE_WINDOW, Vec::new()));
    }
}
