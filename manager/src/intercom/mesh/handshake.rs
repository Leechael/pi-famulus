use crate::intercom::mesh::identity::{
    self, CredentialKind, DeviceIdentity, RootAuthority, VerifyError,
};
use futures_util::FutureExt;
use http_body_util::Empty;
use hyper::body::Bytes;
use hyper::header::{
    HeaderName, CONNECTION, HOST, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_PROTOCOL,
    SEC_WEBSOCKET_VERSION, UPGRADE,
};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, Version};
use hyper_util::rt::TokioIo;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{AlwaysResolvesClientRawPublicKeys, Resumption};
use rustls::crypto::{verify_tls13_signature_with_raw_key, CryptoProvider};
use rustls::pki_types::{CertificateDer, ServerName, SubjectPublicKeyInfoDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::{AlwaysResolvesServerRawPublicKeys, NoServerSessionStorage};
use rustls::sign::CertifiedKey;
use rustls::{
    version::TLS13, CertificateError, ClientConfig, DigitallySignedStruct, DistinguishedName,
    Error as TlsError, HandshakeKind, RootCertStore, ServerConfig, SignatureScheme,
};
use serde::{Deserialize, Serialize};
#[cfg(test)]
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio::time::{timeout_at, Instant};
use tokio_rustls::{TlsAcceptor, TlsConnector, TlsStream};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Message, WebSocketConfig};
use tokio_tungstenite::WebSocketStream;

const HELLO_MAX_BYTES: usize = 16 * 1024;
const APPLICATION_MAX_BYTES: usize = 1024 * 1024;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const ADMISSION_CLOSE_REASON: &str = "not a member";
const PROTOCOL_CLOSE_REASON: &str = "protocol error";
const FIRST_SEEN_FILE: &str = "mesh-first-seen.json";
const FIRST_SEEN_LOCK_KIND: &str = "first-seen";
const SEC_WEBSOCKET_EXTENSIONS: HeaderName = HeaderName::from_static("sec-websocket-extensions");

#[cfg(test)]
thread_local! {
    static CODEC_REJECT: Cell<Option<&'static str>> = const { Cell::new(None) };
}

fn frame_protocol(reason: &'static str) -> HandshakeError {
    #[cfg(test)]
    CODEC_REJECT.with(|slot| slot.set(Some(reason)));
    #[cfg(not(test))]
    let _ = reason;
    HandshakeError::Protocol
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Inbound,
    Outbound,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keep {
    First,
    Second,
}

/// Chooses between two connections in age order (`a` is older, `b` is newer).
pub fn keep(
    local_spki: &[u8],
    peer_spki: &[u8],
    direction_a: Direction,
    direction_b: Direction,
) -> Keep {
    if direction_a == direction_b {
        return Keep::Second;
    }

    let preferred = if local_spki < peer_spki {
        Direction::Outbound
    } else {
        Direction::Inbound
    };
    if direction_a == preferred {
        Keep::First
    } else {
        Keep::Second
    }
}

#[derive(Clone)]
struct CachedEndpointManifest {
    rows: Vec<crate::relay::manifest::Row>,
    credential_not_before_ms: u64,
    credential_not_after_ms: u64,
    expires_at_ms: u64,
    encoded: (String, String),
}

#[derive(Clone)]
pub struct LocalIdentity {
    device: Arc<DeviceIdentity>,
    root_spki: Vec<u8>,
    presentation: Vec<u8>,
    name: String,
    identity_dir: PathBuf,
    root_authority: Option<Arc<RootAuthority>>,
    endpoint_manifest: Arc<Mutex<Option<CachedEndpointManifest>>>,
    #[cfg(test)]
    tls_identity: Option<Arc<CertifiedKey>>,
}

impl LocalIdentity {
    pub fn from_loaded(loaded: identity::LoadedMesh) -> Arc<Self> {
        Arc::new(Self::new(
            Arc::new(loaded.device),
            loaded.root_spki,
            loaded.presentation.as_bytes().to_vec(),
            loaded.name,
            loaded.dir,
            loaded.root.map(Arc::new),
        ))
    }

    pub(super) fn endpoint_manifest(
        &self,
        rt: &crate::intercom::Runtime,
        now: u64,
    ) -> Result<Option<(String, String)>, crate::relay::manifest::Invalid> {
        if rt.cfg.endpoints.is_empty() {
            *self.endpoint_manifest.lock().unwrap() = None;
            return Ok(None);
        }
        let rows = crate::intercom::endpoints::rows(rt, self.device_spki(), &self.name)?;
        let mut cache = self.endpoint_manifest.lock().unwrap();
        if let Some(cached) = cache.as_ref().filter(|cached| {
            cached.rows == rows
                && now >= cached.credential_not_before_ms
                && now < cached.expires_at_ms
                && (now.saturating_add(crate::relay::manifest::ENDPOINT_MANIFEST_REFRESH_MARGIN_MS)
                    < cached.expires_at_ms
                    || cached.expires_at_ms == cached.credential_not_after_ms)
        }) {
            return Ok(Some(cached.encoded.clone()));
        }
        let member =
            crate::relay::manifest::member(self.root_spki(), self.presentation.clone(), now)?;
        let expires_at_ms = member
            .evidence
            .not_after_ms
            .min(now.saturating_add(crate::relay::manifest::ENDPOINT_MANIFEST_LIFETIME_MS));
        let signed = crate::relay::manifest::Publisher {
            state: self.identity_dir(),
            root: self.root_spki(),
            device: &self.device,
            credential: &self.presentation,
        }
        .publish_endpoints(now, rows.clone())?;
        let encoded = (base64_encode(&self.presentation), base64_encode(&signed));
        *cache = Some(CachedEndpointManifest {
            rows,
            credential_not_before_ms: member.evidence.not_before_ms,
            credential_not_after_ms: member.evidence.not_after_ms,
            expires_at_ms,
            encoded: encoded.clone(),
        });
        Ok(Some(encoded))
    }

    pub fn identity_dir(&self) -> &Path {
        &self.identity_dir
    }

    pub(crate) fn new(
        device: Arc<DeviceIdentity>,
        root_spki: Vec<u8>,
        presentation: Vec<u8>,
        name: String,
        identity_dir: PathBuf,
        root_authority: Option<Arc<RootAuthority>>,
    ) -> Self {
        Self {
            device,
            root_spki,
            presentation,
            name,
            identity_dir,
            root_authority,
            endpoint_manifest: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            tls_identity: None,
        }
    }

    #[cfg(test)]
    fn with_tls_identity(mut self, identity: Arc<CertifiedKey>) -> Self {
        self.tls_identity = Some(identity);
        self
    }

    pub fn device_spki(&self) -> &[u8] {
        self.device.spki()
    }

    /// The device name in this identity's credential.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The credential this identity presents.
    pub(super) fn presentation(&self) -> &[u8] {
        &self.presentation
    }

    pub fn root_spki(&self) -> &[u8] {
        &self.root_spki
    }

    /// On the root, the name its registry held for this device when this
    /// identity was loaded.
    pub(super) fn registry_name(&self) -> Option<String> {
        self.root_authority.as_ref()?.member_name(self.device.spki())
    }

    pub fn with_replaced_presentation(&self, presentation: Vec<u8>) -> Arc<Self> {
        let mut next = self.clone();
        // The root renames a device by issuing it a credential under the new name.
        if let Some(name) = identity::issued_member_name(&presentation) {
            next.name = name;
        }
        next.presentation = presentation;
        next.endpoint_manifest = Arc::new(Mutex::new(None));
        Arc::new(next)
    }
}

impl std::fmt::Debug for LocalIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LocalIdentity(<redacted>)")
    }
}

impl std::fmt::Display for LocalIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted mesh identity>")
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Admitted {
    pub peer_spki: Vec<u8>,
    pub peer_name: String,
    pub kind: CredentialKind,
    pub credential_not_after: u64,
    pub direction: Direction,
    pub renewal_only: bool,
    pub presented: Vec<u8>,
    pub tls_kx: String,
    /// The link speaks the v2 wire protocol once it is ready.
    pub wire2: bool,
    pub(crate) traffic: Arc<super::transport::Traffic>,
}

impl Admitted {
    /// Take the counter and the wire version of the socket the peer was
    /// admitted on.
    fn on(mut self, socket: &PreWebSocket) -> Self {
        let mut traffic = super::transport::Traffic::default();
        traffic.inbound = socket.inbound.clone();
        self.traffic = Arc::new(traffic);
        self.wire2 = socket.wire2;
        self
    }
}

impl std::fmt::Debug for Admitted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Admitted")
            .field("peer_spki", &"<redacted>")
            .field("peer_name", &"<redacted>")
            .field("kind", &self.kind)
            .field("credential_not_after", &self.credential_not_after)
            .field("direction", &self.direction)
            .field("renewal_only", &self.renewal_only)
            .field("presented", &"<redacted>")
            .field("tls_kx", &self.tls_kx)
            .finish()
    }
}

impl std::fmt::Display for Admitted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Admitted(<redacted peer identity>)")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandshakeError {
    Tls,
    NotAMember(VerifyError),
    Revoked,
    InviteReused,
    SelfConnection,
    UnexpectedPeer,
    Timeout,
    Protocol,
    Io,
}

impl std::fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::Tls => "mesh TLS handshake failed",
            Self::NotAMember(_) => "peer is not a mesh member",
            Self::Revoked => "peer membership is revoked",
            Self::InviteReused => "invite was already used by another device",
            Self::SelfConnection => "mesh connection points to this device",
            Self::UnexpectedPeer => "mesh listener key does not match the expected peer",
            Self::Timeout => "mesh handshake timed out",
            Self::Protocol => "mesh handshake protocol error",
            Self::Io => "mesh handshake I/O failed",
        };
        f.write_str(message)
    }
}

impl std::error::Error for HandshakeError {}

pub type MeshStream = WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>;

pub struct Established {
    pub stream: MeshStream,
    pub admitted: Admitted,
}

#[cfg(feature = "test-clock")]
impl Established {
    pub async fn send_ping(&mut self) -> Result<(), String> {
        use futures_util::{SinkExt, StreamExt};
        self.stream
            .send(Message::Ping(Vec::new().into()))
            .await
            .map_err(|error| error.to_string())?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Err("pong timeout".into());
            }
            match tokio::time::timeout(left, self.stream.next()).await {
                Ok(Some(Ok(Message::Pong(_)))) => return Ok(()),
                Ok(Some(Ok(Message::Ping(payload)))) => {
                    let _ = self.stream.send(Message::Pong(payload)).await;
                }
                Ok(Some(Ok(Message::Text(_) | Message::Binary(_) | Message::Frame(_)))) => {}
                Ok(Some(Ok(Message::Close(_)))) | Ok(Some(Err(_))) | Ok(None) => {
                    return Err("stream closed".into());
                }
                Err(_) => return Err("pong timeout".into()),
            }
        }
    }

    pub async fn send_text(&mut self, text: &str) -> Result<(), String> {
        use futures_util::SinkExt;
        self.stream
            .send(Message::Text(text.to_string().into()))
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn read_text(&mut self) -> Result<String, String> {
        use futures_util::StreamExt;
        loop {
            match self.stream.next().await {
                Some(Ok(Message::Text(text))) => return Ok(text.to_string()),
                Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                Some(Ok(Message::Binary(_))) => {}
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                    return Err("stream closed".into());
                }
            }
        }
    }

    pub async fn respond_pings(&mut self) {
        use futures_util::{SinkExt, StreamExt};
        let read = async {
            loop {
                match self.stream.next().await {
                    Some(Ok(Message::Ping(payload))) => {
                        let _ = self.stream.send(Message::Pong(payload)).await;
                    }
                    Some(Ok(Message::Pong(_) | Message::Frame(_))) => {}
                    Some(Ok(Message::Text(_) | Message::Binary(_))) => {}
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                }
            }
        };
        let _ = tokio::time::timeout(Duration::from_millis(100), read).await;
    }

    pub async fn send_binary(&mut self, bytes: &[u8]) -> Result<(), String> {
        use futures_util::SinkExt;
        self.stream
            .send(Message::Binary(bytes.to_vec().into()))
            .await
            .map_err(|error| error.to_string())
    }

    pub async fn read_close_code(&mut self) -> Option<u16> {
        use futures_util::StreamExt;
        let read = async {
            loop {
                match self.stream.next().await {
                    Some(Ok(Message::Close(Some(frame)))) => return Some(u16::from(frame.code)),
                    Some(Ok(Message::Close(None))) => return Some(1005),
                    Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                    Some(Ok(Message::Text(_) | Message::Binary(_))) => {}
                    Some(Err(_)) | None => return None,
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), read)
            .await
            .ok()
            .flatten()
    }
}

#[derive(Serialize, Deserialize)]
struct FirstSeenFile {
    version: u8,
    entries: Vec<FirstSeenEntry>,
}

#[derive(Serialize, Deserialize)]
struct FirstSeenEntry {
    invite_id: String,
    spki: String,
    invite_not_after: u64,
}

#[cfg(unix)]
struct FirstSeenLock(std::fs::File);

#[cfg(unix)]
impl FirstSeenLock {
    fn acquire(dir: &Path) -> Result<Self, HandshakeError> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let path = identity::sibling_lock_path(dir, FIRST_SEEN_LOCK_KIND)
            .map_err(|_| HandshakeError::Io)?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .map_err(|_| HandshakeError::Io)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .map_err(|_| HandshakeError::Io)?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(HandshakeError::Io);
        }
        Ok(Self(file))
    }
}

#[cfg(unix)]
impl Drop for FirstSeenLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        let _ = unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[cfg(not(unix))]
struct FirstSeenLock {
    _file: std::fs::File,
}

#[cfg(not(unix))]
impl FirstSeenLock {
    fn acquire(dir: &Path) -> Result<Self, HandshakeError> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(
                identity::sibling_lock_path(dir, FIRST_SEEN_LOCK_KIND)
                    .map_err(|_| HandshakeError::Io)?,
            )
            .map_err(|_| HandshakeError::Io)?;
        // Blocking exclusive lock, released when the handle closes.
        file.lock().map_err(|_| HandshakeError::Io)?;
        Ok(Self { _file: file })
    }
}

#[derive(Debug)]
struct UnknownEd25519Rpk {
    provider: Arc<CryptoProvider>,
    server_pin: Option<[u8; 32]>,
}

impl UnknownEd25519Rpk {
    fn check(
        &self,
        presented: &CertificateDer<'_>,
        extras: &[CertificateDer<'_>],
    ) -> Result<(), TlsError> {
        if !extras.is_empty() || identity::raw_from_spki(presented.as_ref()).is_none() {
            return Err(TlsError::InvalidCertificate(CertificateError::BadEncoding));
        }
        Ok(())
    }

    fn verify_signature(
        &self,
        message: &[u8],
        presented: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature_with_raw_key(
            message,
            &SubjectPublicKeyInfoDer::from(presented.as_ref()),
            signature,
            &self.provider.signature_verification_algorithms,
        )
    }
}

impl ServerCertVerifier for UnknownEd25519Rpk {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        if !ocsp_response.is_empty() {
            return Err(TlsError::InvalidCertificate(CertificateError::BadEncoding));
        }
        self.check(end_entity, intermediates)?;
        if self
            .server_pin
            .is_some_and(|pin| pin != identity::mesh_id(end_entity.as_ref()))
        {
            return Err(TlsError::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            ));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Err(TlsError::General("only TLS 1.3 is configured".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        self.verify_signature(message, cert, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

impl ClientCertVerifier for UnknownEd25519Rpk {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, TlsError> {
        self.check(end_entity, intermediates)?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Err(TlsError::General("only TLS 1.3 is configured".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        self.verify_signature(message, cert, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

fn certified_key(local: &LocalIdentity) -> Result<Arc<CertifiedKey>, HandshakeError> {
    #[cfg(test)]
    if let Some(identity) = &local.tls_identity {
        return Ok(identity.clone());
    }
    device_key(&local.device)
}

fn device_key(device: &DeviceIdentity) -> Result<Arc<CertifiedKey>, HandshakeError> {
    let key = device
        .rustls_signing_key()
        .map_err(|_| HandshakeError::Tls)?;
    Ok(Arc::new(CertifiedKey::new(
        vec![CertificateDer::from(device.spki().to_vec())],
        key,
    )))
}

fn client_config(local: &LocalIdentity) -> Result<Arc<ClientConfig>, HandshakeError> {
    rpk_client_config(certified_key(local)?, None)
}

fn rpk_client_config(
    key: Arc<CertifiedKey>,
    server_pin: Option<[u8; 32]>,
) -> Result<Arc<ClientConfig>, HandshakeError> {
    let provider = Arc::new(super::pqc_kx::pqc_ring_provider());
    let verifier = Arc::new(UnknownEd25519Rpk {
        provider: provider.clone(),
        server_pin,
    });
    let resolver = Arc::new(AlwaysResolvesClientRawPublicKeys::new(key));
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&TLS13])
        .map_err(|_| HandshakeError::Tls)?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_cert_resolver(resolver);
    config.resumption = Resumption::disabled();
    config.enable_sni = false;
    config.enable_early_data = false;
    Ok(Arc::new(config))
}

fn server_config(local: &LocalIdentity) -> Result<Arc<ServerConfig>, HandshakeError> {
    rpk_server_config(certified_key(local)?)
}

pub(crate) fn rpk_server_config(
    key: Arc<CertifiedKey>,
) -> Result<Arc<ServerConfig>, HandshakeError> {
    let provider = Arc::new(super::pqc_kx::pqc_ring_provider());
    let verifier = Arc::new(UnknownEd25519Rpk {
        provider: provider.clone(),
        server_pin: None,
    });
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&TLS13])
        .map_err(|_| HandshakeError::Tls)?
        .with_client_cert_verifier(verifier)
        .with_cert_resolver(Arc::new(AlwaysResolvesServerRawPublicKeys::new(key)));
    config.send_tls13_tickets = 0;
    config.session_storage = Arc::new(NoServerSessionStorage {});
    config.max_early_data_size = 0;
    Ok(Arc::new(config))
}

struct TlsEstablished {
    stream: TlsStream<TcpStream>,
    peer_spki: Vec<u8>,
    handshake_kind: HandshakeKind,
    tickets_received: u32,
    tls_kx: String,
}

async fn dial_tls(
    tcp: TcpStream,
    local: &LocalIdentity,
    deadline: Instant,
) -> Result<TlsEstablished, HandshakeError> {
    dial_tls_with_config(tcp, client_config(local)?, deadline).await
}

async fn dial_tls_with_config(
    tcp: TcpStream,
    config: Arc<ClientConfig>,
    deadline: Instant,
) -> Result<TlsEstablished, HandshakeError> {
    let connector = TlsConnector::from(config);
    let name = ServerName::try_from("mesh.invalid").map_err(|_| HandshakeError::Tls)?;
    let stream = timeout_at(deadline, connector.connect(name, tcp))
        .await
        .map_err(|_| HandshakeError::Timeout)?
        .map_err(|error| {
            if matches!(
                error
                    .get_ref()
                    .and_then(|error| error.downcast_ref::<TlsError>()),
                Some(TlsError::InvalidCertificate(
                    CertificateError::ApplicationVerificationFailure
                ))
            ) {
                HandshakeError::UnexpectedPeer
            } else {
                HandshakeError::Tls
            }
        })?;
    let connection = stream.get_ref().1;
    let peer_spki = peer_spki(connection.peer_certificates())?;
    let handshake_kind = connection.handshake_kind().ok_or(HandshakeError::Tls)?;
    let tickets_received = connection.tls13_tickets_received();
    let tls_kx = super::pqc_kx::format_kx_group(connection);
    Ok(TlsEstablished {
        stream: TlsStream::Client(stream),
        peer_spki,
        handshake_kind,
        tickets_received,
        tls_kx,
    })
}

async fn accept_tls(
    tcp: TcpStream,
    local: &LocalIdentity,
    deadline: Instant,
) -> Result<TlsEstablished, HandshakeError> {
    accept_tls_with_config(tcp, server_config(local)?, deadline).await
}

async fn accept_tls_with_config(
    tcp: TcpStream,
    config: Arc<ServerConfig>,
    deadline: Instant,
) -> Result<TlsEstablished, HandshakeError> {
    let acceptor = TlsAcceptor::from(config);
    let stream = timeout_at(deadline, acceptor.accept(tcp))
        .await
        .map_err(|_| HandshakeError::Timeout)?
        .map_err(|_| HandshakeError::Tls)?;
    let connection = stream.get_ref().1;
    let peer_spki = peer_spki(connection.peer_certificates())?;
    let handshake_kind = connection.handshake_kind().ok_or(HandshakeError::Tls)?;
    let tls_kx = super::pqc_kx::format_kx_group(connection);
    Ok(TlsEstablished {
        stream: TlsStream::Server(stream),
        peer_spki,
        handshake_kind,
        tickets_received: 0,
        tls_kx,
    })
}

fn peer_spki(certificates: Option<&[CertificateDer<'static>]>) -> Result<Vec<u8>, HandshakeError> {
    let certificates = certificates.ok_or(HandshakeError::Tls)?;
    if certificates.len() != 1 || identity::raw_from_spki(certificates[0].as_ref()).is_none() {
        return Err(HandshakeError::Tls);
    }
    Ok(certificates[0].as_ref().to_vec())
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct TrackedTls {
    inner: TlsStream<TcpStream>,
    /// Bytes read so far: a frame still arriving moves it.
    inbound: Arc<AtomicU64>,
    tickets_received: Arc<AtomicU32>,
    tls_failed: Arc<AtomicBool>,
}

impl TrackedTls {
    fn new(
        inner: TlsStream<TcpStream>,
        tickets_received: Arc<AtomicU32>,
        tls_failed: Arc<AtomicBool>,
        inbound: Arc<AtomicU64>,
    ) -> Self {
        let stream = Self {
            inner,
            inbound,
            tickets_received,
            tls_failed,
        };
        stream.refresh_tickets();
        stream
    }

    fn refresh_tickets(&self) {
        let TlsStream::Client(stream) = &self.inner else {
            return;
        };
        self.tickets_received.store(
            stream.get_ref().1.tls13_tickets_received(),
            Ordering::Relaxed,
        );
    }
}

impl AsyncRead for TrackedTls {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buffer.filled().len();
        let result = Pin::new(&mut self.inner).poll_read(cx, buffer);
        let read = buffer.filled().len() - before;
        self.inbound.fetch_add(read as u64, Ordering::Relaxed);
        self.refresh_tickets();
        if matches!(&result, Poll::Ready(Err(error)) if error.kind() == std::io::ErrorKind::InvalidData)
        {
            self.tls_failed.store(true, Ordering::Relaxed);
        }
        result
    }
}

impl AsyncWrite for TrackedTls {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let result = Pin::new(&mut self.inner).poll_write(cx, buffer);
        if matches!(&result, Poll::Ready(Err(error)) if error.kind() == std::io::ErrorKind::InvalidData)
        {
            self.tls_failed.store(true, Ordering::Relaxed);
        }
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[derive(Clone, Copy)]
enum PreRole {
    Client,
    Server,
}

pub(crate) struct PreWebSocket {
    io: TokioIo<hyper::upgrade::Upgraded>,
    /// See `TrackedTls::inbound`. Not counted on the relay server.
    inbound: Arc<AtomicU64>,
    role: PreRole,
    /// Both ends asked for the v2 wire protocol on the upgrade.
    pub(crate) wire2: bool,
}

impl PreWebSocket {
    pub(crate) fn from_upgraded_server(upgraded: hyper::upgrade::Upgraded) -> Self {
        Self {
            io: TokioIo::new(upgraded),
            inbound: Arc::default(),
            role: PreRole::Server,
            wire2: false,
        }
    }

    pub(crate) async fn send(&mut self, message: Message) -> Result<(), HandshakeError> {
        match message {
            Message::Text(text) => self.write_frame(0x1, text.as_bytes()).await,
            Message::Binary(bytes) => self.write_frame(0x2, &bytes).await,
            Message::Close(frame) => {
                let mut payload = Vec::new();
                if let Some(frame) = frame {
                    payload.extend_from_slice(&u16::from(frame.code).to_be_bytes());
                    payload.extend_from_slice(frame.reason.as_bytes());
                }
                self.write_frame(0x8, &payload).await
            }
            _ => Err(HandshakeError::Protocol),
        }
    }

    /// Any input (or EOF) after the one hello, before the relay opens the
    /// application phase, ends admission. Pending consumes no decrypted byte.
    pub(crate) async fn early_input(&mut self) {
        let _ = self.io.read(&mut [0]).await;
    }

    pub(crate) async fn next(&mut self) -> Result<Message, HandshakeError> {
        let mut header = [0_u8; 2];
        self.io
            .read_exact(&mut header)
            .await
            .map_err(|_| HandshakeError::Io)?;
        let opcode = header[0] & 0x0f;
        if header[0] & 0x40 != 0 {
            return Err(frame_protocol("rsv1"));
        }
        if header[0] & 0x20 != 0 {
            return Err(frame_protocol("rsv2"));
        }
        if header[0] & 0x10 != 0 {
            return Err(frame_protocol("rsv3"));
        }
        if opcode == 0x0 {
            return Err(frame_protocol("continuation"));
        }
        if header[0] & 0x80 == 0 {
            return Err(frame_protocol("fin"));
        }
        let masked = header[1] & 0x80 != 0;
        let should_be_masked = matches!(self.role, PreRole::Server);
        if masked != should_be_masked {
            return Err(frame_protocol("mask"));
        }
        let mut length = u64::from(header[1] & 0x7f);
        if length == 126 {
            let mut extended = [0_u8; 2];
            self.io
                .read_exact(&mut extended)
                .await
                .map_err(|_| HandshakeError::Io)?;
            length = u64::from(u16::from_be_bytes(extended));
            if length < 126 {
                return Err(frame_protocol("nonminimal-16"));
            }
        } else if length == 127 {
            let mut extended = [0_u8; 8];
            self.io
                .read_exact(&mut extended)
                .await
                .map_err(|_| HandshakeError::Io)?;
            length = u64::from_be_bytes(extended);
            if length & (1 << 63) != 0 {
                return Err(frame_protocol("len-msb"));
            }
            if length <= u64::from(u16::MAX) {
                return Err(frame_protocol("nonminimal-64"));
            }
        }
        if length > HELLO_MAX_BYTES as u64 {
            return Err(frame_protocol("oversize"));
        }
        if opcode >= 0x8 && length > 125 {
            return Err(frame_protocol("control"));
        }
        if !matches!(opcode, 0x1 | 0x2 | 0x8) {
            return Err(frame_protocol("opcode"));
        }
        let mut mask = [0_u8; 4];
        if masked {
            self.io
                .read_exact(&mut mask)
                .await
                .map_err(|_| HandshakeError::Io)?;
        }
        let mut payload = vec![0_u8; length as usize];
        self.io
            .read_exact(&mut payload)
            .await
            .map_err(|_| HandshakeError::Io)?;
        if masked {
            for (index, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[index % 4];
            }
        }
        match opcode {
            0x1 => String::from_utf8(payload)
                .map(|text| Message::Text(text.into()))
                .map_err(|_| frame_protocol("utf8")),
            0x2 => Ok(Message::Binary(payload.into())),
            0x8 if payload.is_empty() => Ok(Message::Close(None)),
            0x8 if payload.len() >= 2 => {
                let code = CloseCode::from(u16::from_be_bytes([payload[0], payload[1]]));
                let reason =
                    String::from_utf8(payload[2..].to_vec()).map_err(|_| frame_protocol("utf8"))?;
                Ok(Message::Close(Some(CloseFrame {
                    code,
                    reason: reason.into(),
                })))
            }
            0x8 => Err(frame_protocol("close-payload")),
            _ => Err(frame_protocol("opcode")),
        }
    }

    async fn write_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), HandshakeError> {
        let masked = matches!(self.role, PreRole::Client);
        let mut header = Vec::with_capacity(14);
        header.push(0x80 | opcode);
        let mask_bit = if masked { 0x80 } else { 0 };
        match payload.len() {
            0..=125 => header.push(mask_bit | payload.len() as u8),
            126..=65_535 => {
                header.push(mask_bit | 126);
                header.extend_from_slice(&(payload.len() as u16).to_be_bytes());
            }
            _ => {
                header.push(mask_bit | 127);
                header.extend_from_slice(&(payload.len() as u64).to_be_bytes());
            }
        }
        let mut encoded = payload.to_vec();
        if masked {
            let mut mask = [0_u8; 4];
            ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut mask)
                .map_err(|_| HandshakeError::Protocol)?;
            header.extend_from_slice(&mask);
            for (index, byte) in encoded.iter_mut().enumerate() {
                *byte ^= mask[index % 4];
            }
        }
        self.io
            .write_all(&header)
            .await
            .map_err(|_| HandshakeError::Io)?;
        self.io
            .write_all(&encoded)
            .await
            .map_err(|_| HandshakeError::Io)?;
        self.io.flush().await.map_err(|_| HandshakeError::Io)
    }

    pub(crate) async fn into_established(self) -> MeshStream {
        let role = match self.role {
            PreRole::Client => tokio_tungstenite::tungstenite::protocol::Role::Client,
            PreRole::Server => tokio_tungstenite::tungstenite::protocol::Role::Server,
        };
        WebSocketStream::from_raw_socket(self.io, role, Some(application_websocket_config())).await
    }

    #[cfg(test)]
    async fn write_raw(&mut self, bytes: &[u8]) -> Result<(), HandshakeError> {
        self.io
            .write_all(bytes)
            .await
            .map_err(|_| HandshakeError::Io)?;
        self.io.flush().await.map_err(|_| HandshakeError::Io)
    }
}

fn header_contains_token(value: Option<&hyper::header::HeaderValue>, token: &str) -> bool {
    value
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case(token))
        })
}

fn headers_contain_token(
    headers: &hyper::HeaderMap,
    name: &hyper::header::HeaderName,
    token: &str,
) -> bool {
    headers
        .get_all(name)
        .iter()
        .any(|value| header_contains_token(Some(value), token))
}

fn valid_sec_websocket_key(value: Option<&hyper::header::HeaderValue>) -> bool {
    value
        .and_then(|value| value.to_str().ok())
        .and_then(base64_decode)
        .is_some_and(|raw| raw.len() == 16)
}

pub(crate) fn valid_websocket_request(
    request: &Request<hyper::body::Incoming>,
    path: &str,
    reject_extensions: bool,
) -> bool {
    request.method() == Method::GET
        && request.version() == Version::HTTP_11
        && request.uri().path() == path
        && request.uri().query().is_none()
        && headers_contain_token(request.headers(), &CONNECTION, "upgrade")
        && headers_contain_token(request.headers(), &UPGRADE, "websocket")
        && request
            .headers()
            .get(SEC_WEBSOCKET_VERSION)
            .is_some_and(|value| value == "13")
        && valid_sec_websocket_key(request.headers().get(SEC_WEBSOCKET_KEY))
        && !request.headers().contains_key(SEC_WEBSOCKET_PROTOCOL)
        && (!reject_extensions || !request.headers().contains_key(&SEC_WEBSOCKET_EXTENSIONS))
}

fn upgrade_transport_error(tls_failed: &AtomicBool) -> HandshakeError {
    if tls_failed.load(Ordering::Relaxed) {
        HandshakeError::Tls
    } else {
        HandshakeError::Io
    }
}

async fn client_websocket_upgrade(
    tls: TlsStream<TcpStream>,
    tickets_received: Arc<AtomicU32>,
    offer_wire2: bool,
) -> Result<PreWebSocket, HandshakeError> {
    client_websocket_upgrade_on(tls, tickets_received, "/", "mesh.invalid", offer_wire2)
        .await
        .map(|(socket, _)| socket)
}

fn speaks_wire2(headers: &hyper::HeaderMap) -> bool {
    headers
        .get(crate::wire::HEADER)
        .is_some_and(|value| value == crate::wire::VERSION)
}

/// What the socket of a v2 link takes before the kernel has sent it.
const UNSENT_LIMIT: std::ffi::c_int = 16 * 1024;

/// Keeps the kernel from taking much more of a transfer than it can send, so
/// that an urgent frame does not wait behind all of it. Only for a v2 link:
/// there every write is one chunk, and its timeout allows for the wait. Best
/// effort, and not available everywhere.
fn limit_unsent(socket: Socket) {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    // SAFETY: a plain socket option on a descriptor that is open.
    unsafe {
        libc::setsockopt(
            socket,
            libc::IPPROTO_TCP,
            libc::TCP_NOTSENT_LOWAT,
            std::ptr::from_ref(&UNSENT_LIMIT).cast(),
            std::mem::size_of_val(&UNSENT_LIMIT) as libc::socklen_t,
        );
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = (socket, UNSENT_LIMIT);
}

#[cfg(unix)]
type Socket = std::os::fd::RawFd;
#[cfg(not(unix))]
type Socket = ();

fn socket_of(tls: &TlsStream<TcpStream>) -> Socket {
    #[cfg(unix)]
    {
        std::os::fd::AsRawFd::as_raw_fd(tls.get_ref().0)
    }
    #[cfg(not(unix))]
    let _ = tls;
}

/// What a relay advertised on its upgrade response.
fn relay_features(headers: &hyper::HeaderMap) -> Option<String> {
    headers
        .get(crate::relay::wire::FEATURES_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

async fn client_websocket_upgrade_on(
    tls: TlsStream<TcpStream>,
    tickets_received: Arc<AtomicU32>,
    path: &'static str,
    host: &str,
    offer_wire2: bool,
) -> Result<(PreWebSocket, Option<String>), HandshakeError> {
    let socket = socket_of(&tls);
    let tls_failed = Arc::new(AtomicBool::new(false));
    let inbound = Arc::<AtomicU64>::default();
    let io = TokioIo::new(TrackedTls::new(
        tls,
        tickets_received,
        tls_failed.clone(),
        inbound.clone(),
    ));
    let (mut sender, connection) = hyper::client::conn::http1::Builder::new()
        .max_buf_size(HELLO_MAX_BYTES)
        .handshake::<_, Empty<Bytes>>(io)
        .await
        .map_err(|_| HandshakeError::Protocol)?;
    let _connection = AbortOnDrop(tokio::spawn(async move {
        let _ = connection.with_upgrades().await;
    }));
    let key = tokio_tungstenite::tungstenite::handshake::client::generate_key();
    let mut request = Request::builder()
        .method(Method::GET)
        .uri(path)
        .version(Version::HTTP_11)
        .header(HOST, host)
        .header(CONNECTION, "Upgrade")
        .header(UPGRADE, "websocket")
        .header(SEC_WEBSOCKET_VERSION, "13")
        .header(SEC_WEBSOCKET_KEY, &key);
    if offer_wire2 {
        request = request.header(crate::wire::HEADER, crate::wire::VERSION);
    }
    let request = request
        .body(Empty::new())
        .map_err(|_| HandshakeError::Protocol)?;
    let response = sender
        .send_request(request)
        .await
        .map_err(|_| upgrade_transport_error(&tls_failed))?;
    let expected_accept =
        tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes());
    if response.status() != StatusCode::SWITCHING_PROTOCOLS
        || response.version() != Version::HTTP_11
        || !headers_contain_token(response.headers(), &CONNECTION, "upgrade")
        || !headers_contain_token(response.headers(), &UPGRADE, "websocket")
        || response
            .headers()
            .get(SEC_WEBSOCKET_ACCEPT)
            .is_none_or(|value| value.as_bytes() != expected_accept.as_bytes())
        || response.headers().contains_key(SEC_WEBSOCKET_PROTOCOL)
        || response.headers().contains_key(&SEC_WEBSOCKET_EXTENSIONS)
    {
        return Err(HandshakeError::Protocol);
    }
    let features = relay_features(response.headers());
    let wire2 = offer_wire2 && speaks_wire2(response.headers());
    if wire2 && path != RELAY_PATH {
        limit_unsent(socket);
    }
    let upgraded = hyper::upgrade::on(response)
        .await
        .map_err(|_| HandshakeError::Protocol)?;
    Ok((
        PreWebSocket {
            io: TokioIo::new(upgraded),
            inbound,
            role: PreRole::Client,
            wire2,
        },
        features,
    ))
}

async fn server_websocket_upgrade(
    tls: TlsStream<TcpStream>,
    accept_wire2: bool,
) -> Result<PreWebSocket, HandshakeError> {
    server_websocket_upgrade_on(tls, "/", None, accept_wire2).await
}

async fn server_websocket_upgrade_on(
    tls: TlsStream<TcpStream>,
    path: &'static str,
    features: Option<&'static str>,
    accept_wire2: bool,
) -> Result<PreWebSocket, HandshakeError> {
    let socket = socket_of(&tls);
    let tickets_received = Arc::new(AtomicU32::new(0));
    let tls_failed = Arc::new(AtomicBool::new(false));
    let inbound = Arc::<AtomicU64>::default();
    let io = TokioIo::new(TrackedTls::new(
        tls,
        tickets_received,
        tls_failed.clone(),
        inbound.clone(),
    ));
    let (upgrade_tx, upgrade_rx) = oneshot::channel();
    let upgrade_tx = Arc::new(Mutex::new(Some(upgrade_tx)));
    let wire2 = Arc::new(AtomicBool::new(false));
    let offered = wire2.clone();
    let service = service_fn(move |request: Request<hyper::body::Incoming>| {
        let upgrade_tx = upgrade_tx.clone();
        let offered = offered.clone();
        async move {
            let mut response = Response::new(Empty::<Bytes>::new());
            let websocket_accept = request
                .headers()
                .get(SEC_WEBSOCKET_KEY)
                .filter(|_| valid_websocket_request(&request, path, true))
                .and_then(|key| {
                    let accept = tokio_tungstenite::tungstenite::handshake::derive_accept_key(
                        key.as_bytes(),
                    );
                    hyper::header::HeaderValue::from_str(&accept).ok()
                });
            let result = if let Some(accept) = websocket_accept {
                *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
                response.headers_mut().insert(
                    CONNECTION,
                    hyper::header::HeaderValue::from_static("Upgrade"),
                );
                response.headers_mut().insert(
                    UPGRADE,
                    hyper::header::HeaderValue::from_static("websocket"),
                );
                response.headers_mut().insert(SEC_WEBSOCKET_ACCEPT, accept);
                if let Some(features) = features {
                    response.headers_mut().insert(
                        crate::relay::wire::FEATURES_HEADER,
                        hyper::header::HeaderValue::from_static(features),
                    );
                }
                if accept_wire2 && speaks_wire2(request.headers()) {
                    response.headers_mut().insert(
                        crate::wire::HEADER,
                        hyper::header::HeaderValue::from_static(crate::wire::VERSION),
                    );
                    offered.store(true, Ordering::Relaxed);
                }
                Ok(hyper::upgrade::on(request))
            } else {
                *response.status_mut() = StatusCode::BAD_REQUEST;
                Err(HandshakeError::Protocol)
            };
            let mut sender = upgrade_tx
                .lock()
                .map_err(|_| std::io::Error::other("WebSocket upgrade unavailable"))?;
            if let Some(upgrade_tx) = sender.take() {
                let _ = upgrade_tx.send(result);
            }
            Ok::<_, std::io::Error>(response)
        }
    });
    let mut http = hyper::server::conn::http1::Builder::new();
    http.max_buf_size(HELLO_MAX_BYTES);
    let connection = http.serve_connection(io, service).with_upgrades();
    let upgraded = async {
        let on_upgrade = upgrade_rx
            .await
            .map_err(|_| upgrade_transport_error(&tls_failed))??;
        on_upgrade.await.map_err(|_| HandshakeError::Protocol)
    };
    // Poll the HTTP handoff in the connection actor; cancellation drops the
    // whole upgrade without spawning a second server task.
    let (upgraded, ()) = tokio::try_join!(upgraded, async {
        connection
            .await
            .map_err(|_| upgrade_transport_error(&tls_failed))
    })?;
    let wire2 = wire2.load(Ordering::Relaxed);
    if wire2 && path != RELAY_PATH {
        limit_unsent(socket);
    }
    Ok(PreWebSocket {
        io: TokioIo::new(upgraded),
        inbound,
        role: PreRole::Server,
        wire2,
    })
}

const RELAY_PATH: &str = "/relay/v1";

pub(crate) struct RelayTls(TlsEstablished);

pub(crate) struct VerifiedRelayPeer(Vec<u8>);

impl VerifiedRelayPeer {
    pub(crate) fn spki(&self) -> &[u8] {
        &self.0
    }
}

impl RelayTls {
    pub(crate) async fn accept(
        tcp: TcpStream,
        config: Arc<ServerConfig>,
        deadline: Instant,
    ) -> Result<Self, HandshakeError> {
        let tls = accept_tls_with_config(tcp, config, deadline).await?;
        if tls.handshake_kind != HandshakeKind::Full {
            return Err(HandshakeError::Tls);
        }
        Ok(Self(tls))
    }

    pub(crate) fn peer(&self) -> VerifiedRelayPeer {
        VerifiedRelayPeer(self.0.peer_spki.clone())
    }

    #[cfg(test)]
    pub(crate) fn tls_kx(&self) -> &str {
        &self.0.tls_kx
    }

    pub(crate) async fn upgrade(
        self,
        deadline: Instant,
        features: Option<&'static str>,
    ) -> Result<PreWebSocket, HandshakeError> {
        timeout_at(
            deadline,
            // A relay that advertises nothing stands for an old one.
            server_websocket_upgrade_on(self.0.stream, RELAY_PATH, features, features.is_some()),
        )
        .await
        .map_err(|_| HandshakeError::Timeout)?
    }
}

#[cfg(test)]
tokio::task_local! {
    /// Set around a dial that is to act as a client from before v2.
    pub(crate) static JSON_ONLY: ();
}

/// Whether a relay client offers the v2 wire protocol.
pub(crate) fn offers_wire2() -> bool {
    #[cfg(test)]
    let json_only = JSON_ONLY.try_with(|_| ()).is_ok();
    #[cfg(not(test))]
    let json_only = false;
    !json_only
}

/// An upgraded connection to a relay, before admission.
pub(crate) struct RelaySocket {
    pub(crate) stream: MeshStream,
    pub(crate) tls_kx: String,
    /// See `TrackedTls::inbound`.
    pub(crate) inbound: Arc<AtomicU64>,
    /// What the relay advertised on the upgrade.
    pub(crate) features: Option<String>,
    /// The link speaks the v2 wire protocol once it is ready.
    pub(crate) wire2: bool,
}

impl RelaySocket {
    async fn new(socket: PreWebSocket, tls_kx: String, features: Option<String>) -> Self {
        Self {
            inbound: socket.inbound.clone(),
            wire2: socket.wire2,
            stream: socket.into_established().await,
            tls_kx,
            features,
        }
    }
}

#[cfg(test)]
pub(crate) async fn dial_relay_socket(
    tcp: TcpStream,
    device: &DeviceIdentity,
    pin: [u8; 32],
    deadline: Instant,
) -> Result<MeshStream, HandshakeError> {
    dial_pinned_relay(tcp, device, pin, "relay.invalid", deadline).await
}

#[cfg(test)]
pub(crate) async fn dial_pinned_relay(
    tcp: TcpStream,
    device: &DeviceIdentity,
    pin: [u8; 32],
    authority: &str,
    deadline: Instant,
) -> Result<MeshStream, HandshakeError> {
    dial_pinned_relay_with_kx(tcp, device, pin, authority, deadline, false)
        .await
        .map(|socket| socket.stream)
}

pub(crate) async fn dial_pinned_relay_with_kx(
    tcp: TcpStream,
    device: &DeviceIdentity,
    pin: [u8; 32],
    authority: &str,
    deadline: Instant,
    offer_wire2: bool,
) -> Result<RelaySocket, HandshakeError> {
    let config = rpk_client_config(device_key(device)?, Some(pin))?;
    let tls = dial_tls_with_config(tcp, config, deadline).await?;
    if tls.handshake_kind != HandshakeKind::Full || tls.tickets_received != 0 {
        return Err(HandshakeError::Tls);
    }
    let tls_kx = tls.tls_kx;
    let tickets = Arc::new(AtomicU32::new(0));
    let (socket, features) = timeout_at(
        deadline,
        client_websocket_upgrade_on(tls.stream, tickets.clone(), RELAY_PATH, authority, offer_wire2),
    )
    .await
    .map_err(|_| HandshakeError::Timeout)??;
    if tickets.load(Ordering::Relaxed) != 0 {
        return Err(HandshakeError::Tls);
    }
    Ok(RelaySocket::new(socket, tls_kx, features).await)
}

fn native_root_store() -> Result<&'static RootCertStore, HandshakeError> {
    static ROOTS: OnceLock<RootCertStore> = OnceLock::new();
    if let Some(roots) = ROOTS.get() {
        return Ok(roots);
    }
    let mut roots = RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        let _ = roots.add(cert);
    }
    if roots.is_empty() {
        return Err(HandshakeError::Tls);
    }
    Ok(ROOTS.get_or_init(|| roots))
}

pub(crate) async fn dial_https_relay_with_kx(
    tcp: TcpStream,
    server_name: &str,
    authority: &str,
    deadline: Instant,
) -> Result<RelaySocket, HandshakeError> {
    let provider = Arc::new(super::pqc_kx::pqc_ring_provider());
    let roots = native_root_store()?.clone();
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&TLS13])
        .map_err(|_| HandshakeError::Tls)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.resumption = Resumption::disabled();
    config.enable_sni = true;
    config.enable_early_data = false;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let connector = TlsConnector::from(Arc::new(config));
    let name = ServerName::try_from(server_name.to_string()).map_err(|_| HandshakeError::Tls)?;
    let stream = timeout_at(deadline, connector.connect(name, tcp))
        .await
        .map_err(|_| HandshakeError::Timeout)?
        .map_err(|_| HandshakeError::Tls)?;
    let tls_kx = super::pqc_kx::format_kx_group(stream.get_ref().1);
    let tickets = Arc::new(AtomicU32::new(0));
    let (socket, features) = timeout_at(
        deadline,
        client_websocket_upgrade_on(TlsStream::Client(stream), tickets, RELAY_PATH, authority, offers_wire2()),
    )
    .await
    .map_err(|_| HandshakeError::Timeout)??;
    Ok(RelaySocket::new(socket, tls_kx, features).await)
}

#[cfg(test)]
pub(crate) async fn client_plain_websocket_upgrade(
    tcp: TcpStream,
    authority: &str,
    deadline: Instant,
) -> Result<MeshStream, HandshakeError> {
    let (socket, _) = timeout_at(
        deadline,
        client_websocket_upgrade_plain(tcp, RELAY_PATH, authority, false),
    )
    .await
    .map_err(|_| HandshakeError::Timeout)??;
    Ok(socket.into_established().await)
}

#[cfg(test)]
pub(crate) async fn client_plain_websocket_upgrade_featured(
    tcp: TcpStream,
    authority: &str,
    deadline: Instant,
) -> Result<RelaySocket, HandshakeError> {
    let (socket, features) = timeout_at(
        deadline,
        client_websocket_upgrade_plain(tcp, RELAY_PATH, authority, offers_wire2()),
    )
    .await
    .map_err(|_| HandshakeError::Timeout)??;
    Ok(RelaySocket::new(socket, String::new(), features).await)
}

#[cfg(test)]
async fn client_websocket_upgrade_plain(
    tcp: TcpStream,
    path: &'static str,
    host: &str,
    offer_wire2: bool,
) -> Result<(PreWebSocket, Option<String>), HandshakeError> {
    let io = TokioIo::new(tcp);
    let (mut sender, connection) = hyper::client::conn::http1::Builder::new()
        .max_buf_size(HELLO_MAX_BYTES)
        .handshake::<_, Empty<Bytes>>(io)
        .await
        .map_err(|_| HandshakeError::Protocol)?;
    let _connection = AbortOnDrop(tokio::spawn(async move {
        let _ = connection.with_upgrades().await;
    }));
    let key = tokio_tungstenite::tungstenite::handshake::client::generate_key();
    let mut request = Request::builder()
        .method(Method::GET)
        .uri(path)
        .version(Version::HTTP_11)
        .header(HOST, host)
        .header(CONNECTION, "Upgrade")
        .header(UPGRADE, "websocket")
        .header(SEC_WEBSOCKET_VERSION, "13")
        .header(SEC_WEBSOCKET_KEY, &key);
    if offer_wire2 {
        request = request.header(crate::wire::HEADER, crate::wire::VERSION);
    }
    let request = request
        .body(Empty::new())
        .map_err(|_| HandshakeError::Protocol)?;
    let response = sender
        .send_request(request)
        .await
        .map_err(|_| HandshakeError::Io)?;
    let expected_accept =
        tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes());
    if response.status() != StatusCode::SWITCHING_PROTOCOLS
        || response.version() != Version::HTTP_11
        || !headers_contain_token(response.headers(), &CONNECTION, "upgrade")
        || !headers_contain_token(response.headers(), &UPGRADE, "websocket")
        || response
            .headers()
            .get(SEC_WEBSOCKET_ACCEPT)
            .is_none_or(|value| value.as_bytes() != expected_accept.as_bytes())
        || response.headers().contains_key(SEC_WEBSOCKET_PROTOCOL)
        || response.headers().contains_key(&SEC_WEBSOCKET_EXTENSIONS)
    {
        return Err(HandshakeError::Protocol);
    }
    let features = relay_features(response.headers());
    let wire2 = offer_wire2 && speaks_wire2(response.headers());
    let upgraded = hyper::upgrade::on(response)
        .await
        .map_err(|_| HandshakeError::Protocol)?;
    Ok((
        PreWebSocket {
            io: TokioIo::new(upgraded),
            inbound: Arc::default(),
            role: PreRole::Client,
            wire2,
        },
        features,
    ))
}

fn application_websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(APPLICATION_MAX_BYTES))
        .max_frame_size(Some(APPLICATION_MAX_BYTES))
}

#[derive(Serialize)]
struct HelloOut<'a> {
    #[serde(rename = "type")]
    frame_type: &'static str,
    v: u8,
    presentation: String,
    name: &'a str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HelloIn {
    #[serde(rename = "type")]
    frame_type: String,
    v: u8,
    presentation: String,
    // Kept on the wire for compatibility, never used to identify a peer.
    #[serde(rename = "name")]
    _name: String,
}

#[derive(Serialize)]
struct ReadyOut {
    #[serde(rename = "type")]
    frame_type: &'static str,
    v: u8,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadyIn {
    #[serde(rename = "type")]
    frame_type: String,
    v: u8,
}

async fn send_hello(
    stream: &mut PreWebSocket,
    local: &LocalIdentity,
    deadline: Instant,
) -> Result<(), HandshakeError> {
    let frame = serde_json::to_string(&HelloOut {
        frame_type: "mesh_hello",
        v: 1,
        presentation: base64_encode(&local.presentation),
        name: &local.name,
    })
    .map_err(|_| HandshakeError::Protocol)?;
    if frame.len() > HELLO_MAX_BYTES {
        return Err(HandshakeError::Protocol);
    }
    timeout_at(deadline, stream.send(Message::Text(frame.into())))
        .await
        .map_err(|_| HandshakeError::Timeout)?
}

async fn receive_hello(
    stream: &mut PreWebSocket,
    deadline: Instant,
) -> Result<Vec<u8>, HandshakeError> {
    let message = timeout_at(deadline, stream.next())
        .await
        .map_err(|_| HandshakeError::Timeout)??;
    let Message::Text(text) = message else {
        return Err(HandshakeError::Protocol);
    };
    let hello: HelloIn = serde_json::from_str(&text).map_err(|_| HandshakeError::Protocol)?;
    if hello.frame_type != "mesh_hello" || hello.v != 1 {
        return Err(HandshakeError::Protocol);
    }
    base64_decode(&hello.presentation).ok_or(HandshakeError::Protocol)
}

async fn send_ready(stream: &mut PreWebSocket, deadline: Instant) -> Result<(), HandshakeError> {
    let frame = serde_json::to_string(&ReadyOut {
        frame_type: "mesh_ready",
        v: 1,
    })
    .map_err(|_| HandshakeError::Protocol)?;
    timeout_at(deadline, stream.send(Message::Text(frame.into())))
        .await
        .map_err(|_| HandshakeError::Timeout)?
}

async fn receive_ready(stream: &mut PreWebSocket, deadline: Instant) -> Result<(), HandshakeError> {
    let message = timeout_at(deadline, stream.next())
        .await
        .map_err(|_| HandshakeError::Timeout)??;
    let Message::Text(text) = message else {
        return Err(HandshakeError::Protocol);
    };
    let ready: ReadyIn = serde_json::from_str(&text).map_err(|_| HandshakeError::Protocol)?;
    if ready.frame_type != "mesh_ready" || ready.v != 1 {
        return Err(HandshakeError::Protocol);
    }
    Ok(())
}

fn check_first_seen(
    dir: &Path,
    verified: &identity::VerifiedMember,
    now_ms: u64,
) -> Result<(), HandshakeError> {
    let _first_seen_lock = FirstSeenLock::acquire(dir)?;
    // Serialize the identity-directory access with leave as well as other handshakes.
    let _registry_lock = identity::RegistryLock::acquire(dir).map_err(|_| HandshakeError::Io)?;
    if !dir.is_dir() {
        return Err(HandshakeError::Io);
    }
    let path = dir.join(FIRST_SEEN_FILE);
    let mut state = match std::fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice::<FirstSeenFile>(&bytes).map_err(|_| HandshakeError::Io)?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => FirstSeenFile {
            version: 1,
            entries: Vec::new(),
        },
        Err(_) => return Err(HandshakeError::Io),
    };
    if state.version != 1 || !valid_first_seen_entries(&state.entries) {
        return Err(HandshakeError::Io);
    }

    let previous_len = state.entries.len();
    state
        .entries
        .retain(|entry| now_ms < entry.invite_not_after.saturating_add(identity::SKEW_MS));
    let mut changed = state.entries.len() != previous_len;

    if verified.kind == CredentialKind::First {
        let invite_id = verified.invite_id.ok_or(HandshakeError::Protocol)?;
        let invite_not_after = verified.invite_not_after.ok_or(HandshakeError::Protocol)?;
        let invite_id = hex_encode(&invite_id);
        let spki = hex_encode(&verified.spki);
        if let Some(existing) = state
            .entries
            .iter()
            .find(|entry| entry.invite_id == invite_id)
        {
            if existing.spki != spki {
                return Err(HandshakeError::InviteReused);
            }
        } else {
            state.entries.push(FirstSeenEntry {
                invite_id,
                spki,
                invite_not_after,
            });
            changed = true;
        }
    }

    if changed {
        let bytes = serde_json::to_vec_pretty(&state).map_err(|_| HandshakeError::Io)?;
        identity::private_write(&path, &bytes).map_err(|_| HandshakeError::Io)?;
    }
    Ok(())
}

fn valid_first_seen_entries(entries: &[FirstSeenEntry]) -> bool {
    entries.iter().all(|entry| {
        hex_decode(&entry.invite_id).is_some_and(|bytes| bytes.len() == 16)
            && hex_decode(&entry.spki).is_some_and(|spki| identity::raw_from_spki(&spki).is_some())
    })
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn hex_decode(input: &str) -> Option<Vec<u8>> {
    if !input.len().is_multiple_of(2) {
        return None;
    }
    input
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| Some((hex_value(pair[0])? << 4) | hex_value(pair[1])?))
        .collect()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

async fn verify_peer(
    local: Arc<LocalIdentity>,
    peer_tls_spki: Vec<u8>,
    presentation: Vec<u8>,
    now_ms: u64,
    direction: Direction,
    tls_kx: String,
    deadline: Instant,
) -> Result<(Admitted, identity::VerifiedMember), HandshakeError> {
    let (verified, renewal_only) = match identity::verify(
        &local.root_spki,
        Some(&presentation),
        &peer_tls_spki,
        now_ms,
    ) {
        Ok(verified) => (verified, false),
        Err(VerifyError::Expired) if local.root_authority.is_some() => {
            match identity::verify_member_ignore_expiry(
                &local.root_spki,
                &presentation,
                &peer_tls_spki,
            ) {
                Ok(verified) => (verified, true),
                Err(_) => return Err(HandshakeError::NotAMember(VerifyError::Expired)),
            }
        }
        Err(error) => return Err(HandshakeError::NotAMember(error)),
    };
    if verified.spki == local.device.spki() {
        return Err(HandshakeError::SelfConnection);
    }

    let storage_local = local.clone();
    let storage_verified = verified.clone();
    let storage = tokio::task::spawn_blocking(move || -> Result<(), HandshakeError> {
        check_root_admission(&storage_local, &storage_verified, renewal_only, now_ms)?;
        if renewal_only {
            return Ok(());
        }
        check_first_seen(&storage_local.identity_dir, &storage_verified, now_ms)
    });
    timeout_at(deadline, storage)
        .await
        .map_err(|_| HandshakeError::Timeout)?
        .map_err(|_| HandshakeError::Io)??;

    let admitted = Admitted {
        traffic: Default::default(),
        peer_spki: verified.spki.clone(),
        peer_name: verified.name.clone(),
        kind: verified.kind,
        credential_not_after: verified.not_after,
        direction,
        renewal_only,
        presented: presentation,
        tls_kx,
        wire2: false,
    };
    Ok((admitted, verified))
}

fn check_root_admission(
    local: &LocalIdentity,
    peer: &identity::VerifiedMember,
    renewal_only: bool,
    now_ms: u64,
) -> Result<(), HandshakeError> {
    if local.root_authority.is_none() {
        return Ok(());
    }
    RootAuthority::check_peer(
        &local.identity_dir,
        &local.root_spki,
        peer,
        renewal_only,
        now_ms,
    )
    .map_err(|error| match error {
        identity::IdentityError::Revoked => HandshakeError::Revoked,
        identity::IdentityError::InviteUsed => HandshakeError::InviteReused,
        identity::IdentityError::InviteExpired | identity::IdentityError::UnknownMember => {
            HandshakeError::NotAMember(VerifyError::Expired)
        }
        _ => HandshakeError::Io,
    })
}

async fn recheck_root_admission(
    local: Arc<LocalIdentity>,
    peer: identity::VerifiedMember,
    renewal_only: bool,
    now_ms: u64,
    deadline: Instant,
) -> Result<(), HandshakeError> {
    if local.root_authority.is_none() {
        return Ok(());
    }
    let check = tokio::task::spawn_blocking(move || {
        check_root_admission(&local, &peer, renewal_only, now_ms)
    });
    timeout_at(deadline, check)
        .await
        .map_err(|_| HandshakeError::Timeout)?
        .map_err(|_| HandshakeError::Io)?
}

async fn close_for(stream: &mut PreWebSocket, error: HandshakeError, deadline: Instant) {
    let (code, reason) = match error {
        HandshakeError::NotAMember(_)
        | HandshakeError::Revoked
        | HandshakeError::InviteReused
        | HandshakeError::SelfConnection
        | HandshakeError::Timeout => (CloseCode::Policy, ADMISSION_CLOSE_REASON),
        HandshakeError::Protocol => (CloseCode::Protocol, PROTOCOL_CLOSE_REASON),
        HandshakeError::Tls | HandshakeError::UnexpectedPeer | HandshakeError::Io => return,
    };
    let close = stream.send(Message::Close(Some(CloseFrame {
        code,
        reason: reason.into(),
    })));
    if Instant::now() >= deadline {
        let _ = close.now_or_never();
    } else {
        let _ = timeout_at(deadline, close).await;
    }
}

fn pinned_peer_matches(expected: &[u8], peer_spki: &[u8]) -> bool {
    expected == peer_spki
        || (expected.len() == 32 && identity::mesh_id(peer_spki).as_slice() == expected)
}

/// Dials a link that speaks JSON, as the caller of the returned stream does.
pub async fn dial(
    tcp: TcpStream,
    local: Arc<LocalIdentity>,
    expected_peer_spki: Option<Vec<u8>>,
    now_ms: u64,
) -> Result<Established, HandshakeError> {
    dial_as(tcp, local, expected_peer_spki, now_ms, false).await
}

/// `dial`, offering the v2 wire protocol.
pub(crate) async fn dial_wire2(
    tcp: TcpStream,
    local: Arc<LocalIdentity>,
    expected_peer_spki: Option<Vec<u8>>,
    now_ms: u64,
) -> Result<Established, HandshakeError> {
    dial_as(tcp, local, expected_peer_spki, now_ms, true).await
}

async fn dial_as(
    tcp: TcpStream,
    local: Arc<LocalIdentity>,
    expected_peer_spki: Option<Vec<u8>>,
    now_ms: u64,
    wire2: bool,
) -> Result<Established, HandshakeError> {
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let tls = dial_tls(tcp, &local, deadline).await?;
    if tls.handshake_kind != HandshakeKind::Full || tls.tickets_received != 0 {
        return Err(HandshakeError::Tls);
    }
    if expected_peer_spki
        .as_deref()
        .is_some_and(|expected| !pinned_peer_matches(expected, &tls.peer_spki))
    {
        return Err(HandshakeError::UnexpectedPeer);
    }
    let tickets_received = Arc::new(AtomicU32::new(tls.tickets_received));
    let mut stream = timeout_at(
        deadline,
        client_websocket_upgrade(tls.stream, tickets_received.clone(), wire2),
    )
    .await
    .map_err(|_| HandshakeError::Timeout)??;
    if tls.peer_spki == local.device.spki() {
        close_for(&mut stream, HandshakeError::SelfConnection, deadline).await;
        return Err(HandshakeError::SelfConnection);
    }
    if let Err(error) = send_hello(&mut stream, &local, deadline).await {
        close_for(&mut stream, error, deadline).await;
        return Err(error);
    }
    let presentation = match receive_hello(&mut stream, deadline).await {
        Ok(hello) => hello,
        Err(error) => {
            close_for(&mut stream, error, deadline).await;
            return Err(error);
        }
    };
    let (admitted, verified) = match verify_peer(
        local.clone(),
        tls.peer_spki,
        presentation,
        now_ms,
        Direction::Outbound,
        tls.tls_kx,
        deadline,
    )
    .await
    {
        Ok(admitted) => admitted,
        Err(error) => {
            close_for(&mut stream, error, deadline).await;
            return Err(error);
        }
    };
    if tickets_received.load(Ordering::Relaxed) != 0 {
        return Err(HandshakeError::Tls);
    }
    if let Err(error) =
        recheck_root_admission(local, verified, admitted.renewal_only, now_ms, deadline).await
    {
        close_for(&mut stream, error, deadline).await;
        return Err(error);
    }
    if let Err(error) = send_ready(&mut stream, deadline).await {
        close_for(&mut stream, error, deadline).await;
        return Err(error);
    }
    let admitted = admitted.on(&stream);
    let stream = stream.into_established().await;
    Ok(Established { stream, admitted })
}

pub async fn accept(
    tcp: TcpStream,
    local: Arc<LocalIdentity>,
    now_ms: u64,
) -> Result<Established, HandshakeError> {
    accept_timed(tcp, local, now_ms, HANDSHAKE_TIMEOUT, false).await
}

/// `accept`, taking up the v2 wire protocol when the peer offers it.
pub(crate) async fn accept_wire2(
    tcp: TcpStream,
    local: Arc<LocalIdentity>,
    now_ms: u64,
) -> Result<Established, HandshakeError> {
    accept_timed(tcp, local, now_ms, HANDSHAKE_TIMEOUT, true).await
}

async fn accept_timed(
    tcp: TcpStream,
    local: Arc<LocalIdentity>,
    now_ms: u64,
    timeout: Duration,
    wire2: bool,
) -> Result<Established, HandshakeError> {
    let deadline = Instant::now() + timeout;
    let tls = accept_tls(tcp, &local, deadline).await?;
    if tls.handshake_kind != HandshakeKind::Full {
        return Err(HandshakeError::Tls);
    }
    let mut stream = timeout_at(deadline, server_websocket_upgrade(tls.stream, wire2))
        .await
        .map_err(|_| HandshakeError::Timeout)??;
    if tls.peer_spki == local.device.spki() {
        close_for(&mut stream, HandshakeError::SelfConnection, deadline).await;
        return Err(HandshakeError::SelfConnection);
    }
    let presentation = match receive_hello(&mut stream, deadline).await {
        Ok(hello) => hello,
        Err(error) => {
            close_for(&mut stream, error, deadline).await;
            return Err(error);
        }
    };
    let (admitted, verified) = match verify_peer(
        local.clone(),
        tls.peer_spki,
        presentation,
        now_ms,
        Direction::Inbound,
        tls.tls_kx,
        deadline,
    )
    .await
    {
        Ok(admitted) => admitted,
        Err(error) => {
            close_for(&mut stream, error, deadline).await;
            return Err(error);
        }
    };
    if let Err(error) = send_hello(&mut stream, &local, deadline).await {
        close_for(&mut stream, error, deadline).await;
        return Err(error);
    }
    if let Err(error) = receive_ready(&mut stream, deadline).await {
        close_for(&mut stream, error, deadline).await;
        return Err(error);
    }
    if let Err(error) =
        recheck_root_admission(local, verified, admitted.renewal_only, now_ms, deadline).await
    {
        close_for(&mut stream, error, deadline).await;
        return Err(error);
    }
    let admitted = admitted.on(&stream);
    let stream = stream.into_established().await;
    Ok(Established { stream, admitted })
}

pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let bits = ((chunk[0] as u32) << 16)
            | ((chunk.get(1).copied().unwrap_or(0) as u32) << 8)
            | chunk.get(2).copied().unwrap_or(0) as u32;
        output.push(ALPHABET[((bits >> 18) & 0x3f) as usize] as char);
        output.push(ALPHABET[((bits >> 12) & 0x3f) as usize] as char);
        output.push(if chunk.len() > 1 {
            ALPHABET[((bits >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        output.push(if chunk.len() > 2 {
            ALPHABET[(bits & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    output
}

pub(crate) fn base64_decode(input: &str) -> Option<Vec<u8>> {
    if !input.len().is_multiple_of(4) {
        return None;
    }
    let mut output = Vec::with_capacity(input.len() / 4 * 3);
    for (index, chunk) in input.as_bytes().chunks(4).enumerate() {
        let last = index + 1 == input.len() / 4;
        let a = base64_value(chunk[0])?;
        let b = base64_value(chunk[1])?;
        let c = if chunk[2] == b'=' {
            if !last || chunk[3] != b'=' {
                return None;
            }
            0
        } else {
            base64_value(chunk[2])?
        };
        let d = if chunk[3] == b'=' {
            if !last {
                return None;
            }
            0
        } else {
            base64_value(chunk[3])?
        };
        let bits = ((a as u32) << 18) | ((b as u32) << 12) | ((c as u32) << 6) | d as u32;
        output.push((bits >> 16) as u8);
        if chunk[2] != b'=' {
            output.push((bits >> 8) as u8);
        }
        if chunk[3] != b'=' {
            output.push(bits as u8);
        }
    }
    Some(output)
}

fn base64_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intercom::mesh::identity::{join_local, RootAuthority};
    use futures_util::{SinkExt, StreamExt};
    use rustls::client::ResolvesClientCert;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    #[derive(Debug)]
    struct NoLocalIdentity;

    impl ResolvesClientCert for NoLocalIdentity {
        fn resolve(&self, _: &[&[u8]], _: &[SignatureScheme]) -> Option<Arc<CertifiedKey>> {
            None
        }

        fn only_raw_public_keys(&self) -> bool {
            true
        }

        fn has_certs(&self) -> bool {
            false
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "pi-famulus-mesh-handshake-{label}-{}",
                uuid::Uuid::new_v4()
            ));
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct MemberPair {
        _root_dir: TempDir,
        _member_dir: TempDir,
        root: Arc<LocalIdentity>,
        member: Arc<LocalIdentity>,
    }

    impl MemberPair {
        fn new(now_ms: u64) -> Self {
            Self::new_with_member_validity(now_ms, 86_400_000)
        }

        fn new_with_member_validity(now_ms: u64, member_validity_ms: u64) -> Self {
            Self::new_with_member_issued_at(now_ms, now_ms, member_validity_ms)
        }

        fn new_with_member_issued_at(
            root_now_ms: u64,
            member_now_ms: u64,
            member_validity_ms: u64,
        ) -> Self {
            let root_dir = TempDir::new("root");
            let member_dir = TempDir::new("member");
            let mut initialized =
                RootAuthority::init(root_dir.path(), "root", root_now_ms, 86_400_000).unwrap();
            let invite_validity = member_now_ms
                .saturating_sub(root_now_ms)
                .saturating_add(60_000);
            let invite = initialized
                .authority
                .create_invite(root_now_ms, invite_validity, Vec::new())
                .unwrap();
            let joined = join_local(
                member_dir.path(),
                invite.expose_secret(),
                "member",
                root_now_ms,
            )
            .unwrap();
            let member_credential = initialized
                .authority
                .admit_first(
                    joined.credential.as_bytes(),
                    joined.device.spki(),
                    member_now_ms,
                    member_validity_ms,
                )
                .unwrap();
            let root_spki = initialized.authority.root_spki().to_vec();
            let root = Arc::new(LocalIdentity::new(
                Arc::new(initialized.device),
                root_spki.clone(),
                initialized.credential.as_bytes().to_vec(),
                "root".into(),
                root_dir.path().to_path_buf(),
                Some(Arc::new(initialized.authority)),
            ));
            let member = Arc::new(LocalIdentity::new(
                Arc::new(joined.device),
                root_spki,
                member_credential.as_bytes().to_vec(),
                "member".into(),
                member_dir.path().to_path_buf(),
                None,
            ));
            Self {
                _root_dir: root_dir,
                _member_dir: member_dir,
                root,
                member,
            }
        }
    }

    async fn timed_accept(listener: &TcpListener) -> TcpStream {
        tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .expect("accept stalled")
            .expect("accept failed")
            .0
    }

    async fn timed_connect(address: std::net::SocketAddr) -> TcpStream {
        tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(address))
            .await
            .expect("connect stalled")
            .expect("connect failed")
    }

    async fn bounded<T>(fut: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), fut)
            .await
            .expect("test future stalled")
    }

    async fn establish(
        listener_identity: Arc<LocalIdentity>,
        dialer_identity: Arc<LocalIdentity>,
        now_ms: u64,
    ) -> (Established, Established) {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let listener_side = async {
            let tcp = timed_accept(&listener).await;
            accept(tcp, listener_identity, now_ms).await.unwrap()
        };
        let dialer_side = async {
            let tcp = timed_connect(address).await;
            dial(tcp, dialer_identity, None, now_ms).await.unwrap()
        };
        bounded(async { tokio::join!(listener_side, dialer_side) }).await
    }

    #[tokio::test]
    async fn established_stream_accepts_application_frames_larger_than_the_hello_limit() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        let (mut listener, mut dialer) =
            establish(pair.root.clone(), pair.member.clone(), now_ms).await;
        let payload = vec![0x5a; HELLO_MAX_BYTES + 1];
        tokio::time::timeout(
            Duration::from_secs(5),
            dialer.stream.send(Message::Binary(payload.clone().into())),
        )
        .await
        .expect("hello-sized application send stalled")
        .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), listener.stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            Message::Binary(payload.into()),
        );
    }

    #[tokio::test]
    async fn established_stream_refuses_frames_larger_than_one_mebibyte() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        let (mut listener, mut dialer) =
            establish(pair.root.clone(), pair.member.clone(), now_ms).await;
        let payload = vec![0x5a; 1_048_577];
        let send =
            tokio::spawn(async move { dialer.stream.send(Message::Binary(payload.into())).await });
        let received = tokio::time::timeout(Duration::from_secs(5), listener.stream.next())
            .await
            .expect("oversize application receive stalled");
        send.abort();
        assert!(matches!(
            received,
            Some(Err(tokio_tungstenite::tungstenite::Error::Capacity(_)))
        ));
    }

    #[tokio::test]
    async fn same_mesh_members_connect_in_both_directions_without_peer_allowlists() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);

        let (root_listener, member_dialer) =
            establish(pair.root.clone(), pair.member.clone(), now_ms).await;
        assert_eq!(root_listener.admitted.peer_spki, pair.member.device_spki());
        assert_eq!(member_dialer.admitted.peer_spki, pair.root.device_spki());
        assert_eq!(root_listener.admitted.direction, Direction::Inbound);
        assert_eq!(member_dialer.admitted.direction, Direction::Outbound);

        let (member_listener, root_dialer) =
            establish(pair.member.clone(), pair.root.clone(), now_ms).await;
        assert_eq!(member_listener.admitted.peer_spki, pair.root.device_spki());
        assert_eq!(root_dialer.admitted.peer_spki, pair.member.device_spki());
    }

    async fn raw_websocket(
        address: std::net::SocketAddr,
        identity: &LocalIdentity,
    ) -> PreWebSocket {
        let deadline = Instant::now() + Duration::from_secs(5);
        let tcp = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(address))
            .await
            .unwrap()
            .unwrap();
        let tls = dial_tls(tcp, identity, deadline).await.unwrap();
        tokio::time::timeout(
            Duration::from_secs(5),
            client_websocket_upgrade(tls.stream, Arc::new(AtomicU32::new(tls.tickets_received)), false),
        )
        .await
        .unwrap()
        .unwrap()
    }

    async fn raw_dial_receiving_refusal(
        address: std::net::SocketAddr,
        identity: Arc<LocalIdentity>,
    ) -> Message {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stream = raw_websocket(address, &identity).await;
        send_hello(&mut stream, &identity, deadline).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap()
    }

    async fn raw_listener_receiving_refusal(
        listener: TcpListener,
        identity: Arc<LocalIdentity>,
    ) -> Message {
        let deadline = Instant::now() + Duration::from_secs(5);
        let (tcp, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let tls = accept_tls(tcp, &identity, deadline).await.unwrap();
        let mut stream =
            tokio::time::timeout(Duration::from_secs(5), server_websocket_upgrade(tls.stream, false))
                .await
                .unwrap()
                .unwrap();
        receive_hello(&mut stream, deadline).await.unwrap();
        send_hello(&mut stream, &identity, deadline).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap()
    }

    fn assert_admission_close(message: Message) {
        let Message::Close(Some(frame)) = message else {
            panic!("expected an admission close frame, got {message:?}");
        };
        assert_eq!(frame.code, CloseCode::Policy);
        assert_eq!(frame.reason, ADMISSION_CLOSE_REASON);
    }

    fn with_presentation(identity: &LocalIdentity, presentation: Vec<u8>) -> Arc<LocalIdentity> {
        let mut identity = identity.clone();
        identity.presentation = presentation;
        Arc::new(identity)
    }

    fn impostor(identity: &LocalIdentity, signer: &LocalIdentity) -> Arc<LocalIdentity> {
        let certified = Arc::new(CertifiedKey::new(
            vec![CertificateDer::from(identity.device_spki().to_vec())],
            signer.device.rustls_signing_key().unwrap(),
        ));
        Arc::new(identity.clone().with_tls_identity(certified))
    }

    async fn handshake_results(
        listener_identity: Arc<LocalIdentity>,
        dialer_identity: Arc<LocalIdentity>,
        now_ms: u64,
    ) -> (
        Result<Established, HandshakeError>,
        Result<Established, HandshakeError>,
    ) {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let listener_side = async {
            let tcp = timed_accept(&listener).await;
            accept(tcp, listener_identity, now_ms).await
        };
        let dialer_side = async {
            let tcp = timed_connect(address).await;
            dial(tcp, dialer_identity, None, now_ms).await
        };
        bounded(async { tokio::join!(listener_side, dialer_side) }).await
    }

    #[tokio::test]
    async fn dialer_pin_mismatch_is_refused_before_sending_http_or_hello_bytes() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let listener_side = async {
            let tcp = timed_accept(&listener).await;
            let mut tls = accept_tls(tcp, &pair.root, Instant::now() + Duration::from_secs(5))
                .await
                .unwrap();
            let mut application = Vec::new();
            let read = tokio::time::timeout(
                Duration::from_secs(2),
                tls.stream.read_to_end(&mut application),
            )
            .await
            .unwrap();
            if let Err(error) = read {
                assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
            }
            application
        };
        let dialer_side = async {
            let tcp = timed_connect(address).await;
            dial(
                tcp,
                pair.member.clone(),
                Some(pair.member.device_spki().to_vec()),
                now_ms,
            )
            .await
        };
        let (application, dialer_result) =
            bounded(async { tokio::join!(listener_side, dialer_side) }).await;
        assert!(application.is_empty());
        assert_eq!(dialer_result.err(), Some(HandshakeError::UnexpectedPeer));
    }

    #[tokio::test]
    async fn dialer_fingerprint_pin_mismatch_is_refused_before_sending_http_or_hello_bytes() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let listener_side = async {
            let tcp = timed_accept(&listener).await;
            let mut tls = accept_tls(tcp, &pair.root, Instant::now() + Duration::from_secs(5))
                .await
                .unwrap();
            let mut application = Vec::new();
            let read = tokio::time::timeout(
                Duration::from_secs(2),
                tls.stream.read_to_end(&mut application),
            )
            .await
            .unwrap();
            if let Err(error) = read {
                assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
            }
            application
        };
        let dialer_side = async {
            let tcp = timed_connect(address).await;
            dial(
                tcp,
                pair.member.clone(),
                Some(identity::mesh_id(pair.member.device_spki()).to_vec()),
                now_ms,
            )
            .await
        };
        let (application, dialer_result) =
            bounded(async { tokio::join!(listener_side, dialer_side) }).await;
        assert!(application.is_empty());
        assert_eq!(dialer_result.err(), Some(HandshakeError::UnexpectedPeer));
    }

    #[tokio::test]
    async fn dialer_fingerprint_pin_of_the_listener_establishes() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        let pin = identity::mesh_id(pair.root.device_spki()).to_vec();
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let listener_identity = pair.root.clone();
        let dialer_identity = pair.member.clone();
        let listener_side = async {
            let tcp = timed_accept(&listener).await;
            accept(tcp, listener_identity, now_ms).await
        };
        let dialer_side = async {
            let tcp = timed_connect(address).await;
            dial(tcp, dialer_identity, Some(pin), now_ms).await
        };
        let (listener_result, dialer_result) =
            bounded(async { tokio::join!(listener_side, dialer_side) }).await;
        listener_result.unwrap();
        dialer_result.unwrap();
    }

    #[tokio::test]
    async fn tls_rejects_advertised_spki_without_its_private_key_in_both_roles() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);

        let (listener, dialer) = handshake_results(
            pair.root.clone(),
            impostor(&pair.member, &pair.root),
            now_ms,
        )
        .await;
        assert_eq!(listener.err(), Some(HandshakeError::Tls));
        assert_eq!(dialer.err(), Some(HandshakeError::Tls));

        let (listener, dialer) = handshake_results(
            impostor(&pair.member, &pair.root),
            pair.root.clone(),
            now_ms,
        )
        .await;
        assert_eq!(listener.err(), Some(HandshakeError::Tls));
        assert_eq!(dialer.err(), Some(HandshakeError::Tls));
    }

    #[tokio::test]
    async fn admission_storage_lock_is_bounded_by_the_total_handshake_deadline() {
        let now_ms = 1_000_000;
        let root_dir = TempDir::new("blocked-admission-root");
        let first_dir = TempDir::new("blocked-admission-first");
        let mut initialized =
            RootAuthority::init(root_dir.path(), "root", now_ms, 86_400_000).unwrap();
        let invite = initialized
            .authority
            .create_invite(now_ms, 60_000, Vec::new())
            .unwrap();
        let first = join_local(first_dir.path(), invite.expose_secret(), "first", now_ms).unwrap();
        let first_spki = first.device.spki().to_vec();
        let first_presentation = first.credential.as_bytes().to_vec();
        let root = Arc::new(LocalIdentity::new(
            Arc::new(initialized.device),
            initialized.authority.root_spki().to_vec(),
            initialized.credential.as_bytes().to_vec(),
            "root".into(),
            root_dir.path().to_path_buf(),
            Some(Arc::new(initialized.authority)),
        ));
        let held_lock = FirstSeenLock::acquire(root_dir.path()).unwrap();

        tokio::time::pause();
        let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
        let task = tokio::spawn(verify_peer(
            root,
            first_spki,
            first_presentation,
            now_ms,
            Direction::Inbound,
            String::new(),
            deadline,
        ));
        tokio::task::yield_now().await;
        tokio::time::advance(HANDSHAKE_TIMEOUT + Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        let finished_at_deadline = task.is_finished();
        drop(held_lock);
        tokio::time::resume();
        let result = task.await.unwrap();
        assert!(
            finished_at_deadline,
            "storage work escaped the handshake deadline"
        );
        assert_eq!(result.err(), Some(HandshakeError::Timeout));
    }

    #[tokio::test]
    async fn listener_sends_no_hello_until_dialer_presentation_is_verified() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server_identity = pair.root.clone();
        let server = async move {
            let tcp = timed_accept(&listener).await;
            accept(tcp, server_identity, now_ms).await
        };
        let client = async {
            let mut stream = raw_websocket(address, &pair.member).await;
            assert!(
                tokio::time::timeout(Duration::from_millis(25), stream.next())
                    .await
                    .is_err(),
                "listener disclosed a hello before receiving the dialer presentation",
            );
            let deadline = Instant::now() + Duration::from_secs(5);
            send_hello(&mut stream, &pair.member, deadline)
                .await
                .unwrap();
            receive_hello(&mut stream, deadline).await.unwrap();
            send_ready(&mut stream, deadline).await.unwrap();
        };
        let (server_result, ()) = bounded(async { tokio::join!(server, client) }).await;
        assert!(server_result.is_ok());
    }

    #[tokio::test]
    async fn stalled_tls_accept_times_out_at_literal_fifteen_seconds() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server_identity = pair.root.clone();
        let (accepted_tx, accepted_rx) = oneshot::channel();
        let (start_tx, start_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            let tcp = timed_accept(&listener).await;
            accepted_tx.send(()).unwrap();
            start_rx.await.unwrap();
            accept(tcp, server_identity, now_ms).await
        });
        let tcp = timed_connect(address).await;
        accepted_rx.await.unwrap();

        tokio::time::pause();
        start_tx.send(()).unwrap();
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(14_900)).await;
        tokio::task::yield_now().await;
        assert!(!server.is_finished(), "TLS timeout fired before 15 seconds");
        tokio::time::advance(Duration::from_millis(101)).await;
        tokio::task::yield_now().await;
        assert!(
            server.is_finished(),
            "stalled TLS remained open after 15 seconds"
        );
        assert_eq!(server.await.unwrap().err(), Some(HandshakeError::Timeout));
        tokio::time::resume();
        drop(tcp);
    }

    #[test]
    fn handshake_timeout_is_fifteen_seconds() {
        assert_eq!(HANDSHAKE_TIMEOUT, Duration::from_secs(15));
    }

    #[tokio::test]
    async fn missing_hello_and_missing_ready_timeout_on_paused_tokio_time() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        let timeout = Duration::from_secs(2);

        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server_identity = pair.root.clone();
        let server = tokio::spawn(async move {
            let tcp = timed_accept(&listener).await;
            accept_timed(tcp, server_identity, now_ms, timeout, false).await
        });
        let mut stream = raw_websocket(address, &pair.member).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(!server.is_finished(), "hello timeout fired before 250 ms");
        tokio::time::sleep(Duration::from_millis(2_750)).await;
        assert!(
            server.is_finished(),
            "missing hello remained open after 3 s"
        );
        assert_eq!(server.await.unwrap().err(), Some(HandshakeError::Timeout));
        assert_admission_close(
            tokio::time::timeout(Duration::from_secs(1), stream.next())
                .await
                .unwrap()
                .unwrap(),
        );

        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server_identity = pair.root.clone();
        let server = tokio::spawn(async move {
            let tcp = timed_accept(&listener).await;
            accept_timed(tcp, server_identity, now_ms, timeout, false).await
        });
        let mut stream = raw_websocket(address, &pair.member).await;
        let deadline = Instant::now() + Duration::from_secs(5);
        send_hello(&mut stream, &pair.member, deadline)
            .await
            .unwrap();
        receive_hello(&mut stream, deadline).await.unwrap();
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(!server.is_finished(), "ready timeout fired before 250 ms");
        tokio::time::sleep(Duration::from_millis(2_750)).await;
        assert!(
            server.is_finished(),
            "missing ready remained open after 3 s"
        );
        assert_eq!(server.await.unwrap().err(), Some(HandshakeError::Timeout));
        assert_admission_close(
            tokio::time::timeout(Duration::from_secs(1), stream.next())
                .await
                .unwrap()
                .unwrap(),
        );
    }

    #[tokio::test]
    async fn websocket_transport_drop_is_reported_as_io_not_protocol() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server_identity = pair.root.clone();
        let server = async move {
            let tcp = timed_accept(&listener).await;
            accept(tcp, server_identity, now_ms).await
        };
        let client = async {
            let stream = raw_websocket(address, &pair.member).await;
            drop(stream);
        };
        let (server_result, ()) = bounded(async { tokio::join!(server, client) }).await;
        assert_eq!(server_result.err(), Some(HandshakeError::Io));
    }

    #[tokio::test]
    async fn websocket_upgrade_requires_root_path_and_no_subprotocol() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        for (path, subprotocol) in [("/other", None), ("/", Some("other-protocol"))] {
            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let address = listener.local_addr().unwrap();
            let server_identity = pair.root.clone();
            let server = async move {
                let tcp = timed_accept(&listener).await;
                accept(tcp, server_identity, now_ms).await
            };
            let client = async {
                let deadline = Instant::now() + Duration::from_secs(5);
                let tcp = timed_connect(address).await;
                let tls = dial_tls(tcp, &pair.member, deadline).await.unwrap();
                let mut request = format!("wss://mesh.invalid{path}")
                    .into_client_request()
                    .unwrap();
                if let Some(protocol) = subprotocol {
                    request.headers_mut().insert(
                        tokio_tungstenite::tungstenite::http::header::SEC_WEBSOCKET_PROTOCOL,
                        protocol.parse().unwrap(),
                    );
                }
                tokio_tungstenite::client_async_with_config(
                    request,
                    tls.stream,
                    Some(application_websocket_config()),
                )
                .await
            };
            let (server_result, client_result) =
                bounded(async { tokio::join!(server, client) }).await;
            assert_eq!(server_result.err(), Some(HandshakeError::Protocol));
            assert!(client_result.is_err());
        }
    }

    #[tokio::test]
    async fn pre_admission_oversize_headers_are_refused_before_hello_or_ready_bodies() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server_identity = pair.root.clone();
        let server = async move {
            let mut results = Vec::new();
            for _ in 0..2 {
                let tcp = timed_accept(&listener).await;
                results.push(accept(tcp, server_identity.clone(), now_ms).await);
            }
            results
        };
        let client = async {
            let announced = (HELLO_MAX_BYTES as u16 + 1).to_be_bytes();
            let header = [0x81, 0xfe, announced[0], announced[1], 0, 0, 0, 0];

            let mut hello = raw_websocket(address, &pair.member).await;
            tokio::time::timeout(Duration::from_secs(5), hello.write_raw(&header))
                .await
                .unwrap()
                .unwrap();
            let close = tokio::time::timeout(Duration::from_secs(2), hello.next())
                .await
                .unwrap()
                .unwrap();
            assert_protocol_close(close);

            let mut ready = raw_websocket(address, &pair.member).await;
            let deadline = Instant::now() + Duration::from_secs(5);
            send_hello(&mut ready, &pair.member, deadline)
                .await
                .unwrap();
            receive_hello(&mut ready, deadline).await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), ready.write_raw(&header))
                .await
                .unwrap()
                .unwrap();
            let close = tokio::time::timeout(Duration::from_secs(2), ready.next())
                .await
                .unwrap()
                .unwrap();
            assert_protocol_close(close);
        };
        let (server_results, ()) = bounded(async { tokio::join!(server, client) }).await;
        assert_eq!(server_results.len(), 2);
        for result in server_results {
            assert_eq!(result.err(), Some(HandshakeError::Protocol));
        }
    }

    #[tokio::test]
    async fn wrong_ready_type_and_version_are_protocol_errors() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        for wrong_ready in [r#"{"type":"x","v":1}"#, r#"{"type":"mesh_ready","v":2}"#] {
            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let address = listener.local_addr().unwrap();
            let server_identity = pair.root.clone();
            let server = async move {
                let tcp = timed_accept(&listener).await;
                accept(tcp, server_identity, now_ms).await
            };
            let client = async {
                let mut stream = raw_websocket(address, &pair.member).await;
                let deadline = Instant::now() + Duration::from_secs(5);
                send_hello(&mut stream, &pair.member, deadline)
                    .await
                    .unwrap();
                receive_hello(&mut stream, deadline).await.unwrap();
                tokio::time::timeout(
                    Duration::from_secs(2),
                    stream.send(Message::Text(wrong_ready.into())),
                )
                .await
                .unwrap()
                .unwrap();
                tokio::time::timeout(Duration::from_secs(2), stream.next())
                    .await
                    .unwrap()
                    .unwrap()
            };
            let (server_result, close) = bounded(async { tokio::join!(server, client) }).await;
            assert_eq!(server_result.err(), Some(HandshakeError::Protocol));
            assert_protocol_close(close);
        }
    }

    #[tokio::test]
    async fn protocol_failures_are_isolated_and_listener_accepts_a_valid_peer_afterwards() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server_identity = pair.root.clone();
        let server = async move {
            let mut results = Vec::new();
            for _ in 0..6 {
                let tcp = timed_accept(&listener).await;
                results.push(accept(tcp, server_identity.clone(), now_ms).await);
            }
            results
        };
        let clients = async {
            let mut stream = raw_websocket(address, &pair.member).await;
            let announced = (HELLO_MAX_BYTES as u16 + 1).to_be_bytes();
            tokio::time::timeout(
                Duration::from_secs(5),
                stream.write_raw(&[0x81, 0xfe, announced[0], announced[1], 0, 0, 0, 0]),
            )
            .await
            .unwrap()
            .unwrap();
            let close = tokio::time::timeout(Duration::from_secs(5), stream.next())
                .await
                .unwrap()
                .unwrap();
            let Message::Close(Some(frame)) = close else {
                panic!("expected close for oversized hello: {close:?}");
            };
            assert_eq!(frame.code, CloseCode::Protocol);
            assert_eq!(frame.reason, PROTOCOL_CLOSE_REASON);

            let mut stream = raw_websocket(address, &pair.member).await;
            stream
                .send(Message::Text(r#"{"type":"mesh_ready","v":1}"#.into()))
                .await
                .unwrap();
            assert_protocol_close(
                tokio::time::timeout(Duration::from_secs(5), stream.next())
                    .await
                    .unwrap()
                    .unwrap(),
            );

            let mut stream = raw_websocket(address, &pair.member).await;
            let binary_hello = serde_json::to_vec(&HelloOut {
                frame_type: "mesh_hello",
                v: 1,
                presentation: base64_encode(&pair.member.presentation),
                name: &pair.member.name,
            })
            .unwrap();
            stream
                .send(Message::Binary(binary_hello.into()))
                .await
                .unwrap();
            assert_protocol_close(
                tokio::time::timeout(Duration::from_secs(5), stream.next())
                    .await
                    .unwrap()
                    .unwrap(),
            );

            let mut stream = raw_websocket(address, &pair.member).await;
            let deadline = Instant::now() + Duration::from_secs(5);
            send_hello(&mut stream, &pair.member, deadline)
                .await
                .unwrap();
            receive_hello(&mut stream, deadline).await.unwrap();
            stream
                .send(Message::Text(
                    r#"{"type":"mesh_hello","v":1,"presentation":"","name":"late"}"#.into(),
                ))
                .await
                .unwrap();
            assert_protocol_close(
                tokio::time::timeout(Duration::from_secs(5), stream.next())
                    .await
                    .unwrap()
                    .unwrap(),
            );

            let tcp = timed_connect(address).await;
            drop(tcp);

            let tcp = timed_connect(address).await;
            dial(tcp, pair.member.clone(), None, now_ms).await
        };
        let (server_results, valid_client) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(server, clients)
        })
        .await
        .expect("protocol isolation test stalled");
        assert_eq!(
            server_results[0].as_ref().err(),
            Some(&HandshakeError::Protocol)
        );
        assert_eq!(
            server_results[1].as_ref().err(),
            Some(&HandshakeError::Protocol)
        );
        assert_eq!(
            server_results[2].as_ref().err(),
            Some(&HandshakeError::Protocol)
        );
        assert_eq!(
            server_results[3].as_ref().err(),
            Some(&HandshakeError::Protocol)
        );
        assert_eq!(server_results[4].as_ref().err(), Some(&HandshakeError::Tls));
        assert!(server_results[5].is_ok());
        assert!(valid_client.is_ok());
    }

    fn assert_protocol_close(message: Message) {
        let Message::Close(Some(frame)) = message else {
            panic!("expected protocol close frame, got {message:?}");
        };
        assert_eq!(frame.code, CloseCode::Protocol);
        assert_eq!(frame.reason, PROTOCOL_CLOSE_REASON);
    }

    #[tokio::test]
    async fn self_connection_is_reported_by_both_roles() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        let (listener, dialer) =
            handshake_results(pair.root.clone(), pair.root.clone(), now_ms).await;
        assert_eq!(listener.err(), Some(HandshakeError::SelfConnection));
        assert_eq!(dialer.err(), Some(HandshakeError::SelfConnection));

        let socket = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = socket.local_addr().unwrap();
        let listener_side = async {
            let tcp = timed_accept(&socket).await;
            accept(tcp, pair.root.clone(), now_ms).await
        };
        let raw_side = async {
            let mut stream = raw_websocket(address, &pair.root).await;
            tokio::time::timeout(Duration::from_secs(5), stream.next())
                .await
                .unwrap()
                .unwrap()
        };
        let (listener, close) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(listener_side, raw_side)
        })
        .await
        .expect("self-connection refusal test stalled");
        assert_eq!(listener.err(), Some(HandshakeError::SelfConnection));
        assert_admission_close(close);
    }

    #[tokio::test]
    async fn admission_uses_the_credential_names_in_both_roles() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        let mut root = (*pair.root).clone();
        let mut member = (*pair.member).clone();
        root.name = "impostor".into();
        member.name.clear();
        let (listener, dialer) = handshake_results(Arc::new(root), Arc::new(member), now_ms).await;
        assert_eq!(
            (
                listener.ok().unwrap().admitted.peer_name,
                dialer.ok().unwrap().admitted.peer_name
            ),
            ("member".into(), "root".into()),
        );
    }

    #[tokio::test]
    async fn root_refuses_a_revoked_first_invite() {
        assert_root_refuses_first_invite(false).await;
    }

    #[tokio::test]
    async fn root_allows_a_lost_member_credential_retry_without_a_local_first_seen_entry() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        let mut authority = RootAuthority::load(pair.root.identity_dir()).unwrap();
        let invite = authority.create_invite(now_ms, 60_000, Vec::new()).unwrap();
        let first_dir = TempDir::new("lost-member");
        let first = join_local(first_dir.path(), invite.expose_secret(), "first", now_ms).unwrap();
        authority
            .admit_first(
                first.credential.as_bytes(),
                first.device.spki(),
                now_ms,
                86_400_000,
            )
            .unwrap();
        let peer = Arc::new(LocalIdentity::new(
            Arc::new(first.device),
            pair.root.root_spki().to_vec(),
            first.credential.as_bytes().to_vec(),
            "first".into(),
            first_dir.path().to_path_buf(),
            None,
        ));

        let (listener, dialer) =
            handshake_results(pair.root.clone(), peer.clone(), now_ms + 1).await;
        assert_eq!(
            listener.map(|connection| connection.admitted.kind),
            Ok(CredentialKind::First)
        );
        assert!(dialer.is_ok());
        let (listener, dialer) = handshake_results(peer, pair.root, now_ms + 2).await;
        assert_eq!(
            dialer.map(|connection| connection.admitted.kind),
            Ok(CredentialKind::First)
        );
        assert!(listener.is_ok());
    }

    #[tokio::test]
    async fn root_refuses_a_used_first_invite_without_a_local_first_seen_entry() {
        assert_root_refuses_first_invite(true).await;
    }

    async fn assert_root_refuses_first_invite(used: bool) {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        let mut authority = RootAuthority::load(pair.root.identity_dir()).unwrap();
        let invite = authority.create_invite(now_ms, 60_000, Vec::new()).unwrap();
        let first_dir = TempDir::new("refused-first");
        let first = join_local(first_dir.path(), invite.expose_secret(), "first", now_ms).unwrap();
        let error = if used {
            let other_dir = TempDir::new("original-redeemer");
            let other =
                join_local(other_dir.path(), invite.expose_secret(), "original", now_ms).unwrap();
            authority
                .admit_first(
                    other.credential.as_bytes(),
                    other.device.spki(),
                    now_ms,
                    86_400_000,
                )
                .unwrap();
            HandshakeError::InviteReused
        } else {
            let id = authority.last_invite_id().unwrap();
            authority.revoke_invite(&id).unwrap();
            HandshakeError::Revoked
        };
        let peer = Arc::new(LocalIdentity::new(
            Arc::new(first.device),
            pair.root.root_spki().to_vec(),
            first.credential.as_bytes().to_vec(),
            "first".into(),
            first_dir.path().to_path_buf(),
            None,
        ));

        let (listener, _) = handshake_results(pair.root.clone(), peer.clone(), now_ms).await;
        assert_eq!(listener.err(), Some(error));
        let (_, dialer) = handshake_results(peer, pair.root, now_ms).await;
        assert_eq!(dialer.err(), Some(error));
    }

    #[tokio::test]
    async fn root_refuses_admission_if_its_registry_is_unavailable() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        std::fs::remove_file(pair.root.identity_dir().join("mesh-registry.json")).unwrap();
        let (listener, _) = handshake_results(pair.root.clone(), pair.member.clone(), now_ms).await;
        assert_eq!(listener.err(), Some(HandshakeError::Io));
        let (_, dialer) = handshake_results(pair.member, pair.root, now_ms).await;
        assert_eq!(dialer.err(), Some(HandshakeError::Io));
    }

    #[tokio::test]
    async fn listener_rechecks_root_registry_after_ready_and_fails_closed() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let listener_side = async {
            let tcp = timed_accept(&listener).await;
            accept(tcp, pair.root.clone(), now_ms).await
        };
        let peer_side = async {
            let mut stream = raw_websocket(address, &pair.member).await;
            let deadline = Instant::now() + Duration::from_secs(5);
            send_hello(&mut stream, &pair.member, deadline)
                .await
                .unwrap();
            receive_hello(&mut stream, deadline).await.unwrap();
            std::fs::write(
                pair.root.identity_dir().join("mesh-registry.json"),
                b"corrupt",
            )
            .unwrap();
            send_ready(&mut stream, deadline).await.unwrap();
            // Keep the socket alive long enough for accept to read ready, even on Windows.
            let _ = tokio::time::timeout(Duration::from_millis(500), stream.next()).await;
        };
        let (result, ()) = bounded(async { tokio::join!(listener_side, peer_side) }).await;
        assert_eq!(result.err(), Some(HandshakeError::Io));
    }

    #[tokio::test]
    async fn listener_rechecks_root_revocation_after_ready_before_admitting() {
        let now_ms = 1_000_000;
        let root_dir = TempDir::new("ready-race-root");
        let member_dir = TempDir::new("ready-race-member");
        let mut initialized =
            RootAuthority::init(root_dir.path(), "root", now_ms, 86_400_000).unwrap();
        let invite = initialized
            .authority
            .create_invite(now_ms, 60_000, Vec::new())
            .unwrap();
        let member =
            join_local(member_dir.path(), invite.expose_secret(), "member", now_ms).unwrap();
        let member_credential = initialized
            .authority
            .admit_first(
                member.credential.as_bytes(),
                member.device.spki(),
                now_ms,
                86_400_000,
            )
            .unwrap();
        let member_spki = member.device.spki().to_vec();
        let root_spki = initialized.authority.root_spki().to_vec();
        let root = Arc::new(LocalIdentity::new(
            Arc::new(initialized.device),
            root_spki.clone(),
            initialized.credential.as_bytes().to_vec(),
            "root".into(),
            root_dir.path().to_path_buf(),
            Some(Arc::new(RootAuthority::load(root_dir.path()).unwrap())),
        ));
        let member = Arc::new(LocalIdentity::new(
            Arc::new(member.device),
            root_spki,
            member_credential.as_bytes().to_vec(),
            "member".into(),
            member_dir.path().to_path_buf(),
            None,
        ));

        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let listener_side = async {
            let tcp = timed_accept(&listener).await;
            accept(tcp, root, now_ms).await
        };
        let peer_side = async {
            let mut stream = raw_websocket(address, &member).await;
            let deadline = Instant::now() + Duration::from_secs(5);
            send_hello(&mut stream, &member, deadline).await.unwrap();
            receive_hello(&mut stream, deadline).await.unwrap();
            initialized.authority.revoke(&member_spki).unwrap();
            send_ready(&mut stream, deadline).await.unwrap();
            tokio::time::timeout(Duration::from_secs(1), stream.next())
                .await
                .ok()
                .and_then(Result::ok)
        };
        let (listener_result, close) =
            bounded(async { tokio::join!(listener_side, peer_side) }).await;
        assert_eq!(listener_result.err(), Some(HandshakeError::Revoked));
        assert_admission_close(close.expect("revocation refusal close frame"));
    }

    #[tokio::test]
    async fn root_refuses_revoked_member_while_non_root_admits_until_expiry() {
        let now_ms = 1_000_000;
        let root_dir = TempDir::new("revocation-root");
        let revoked_dir = TempDir::new("revoked-member");
        let non_root_dir = TempDir::new("non-root-member");
        let mut initialized =
            RootAuthority::init(root_dir.path(), "root", now_ms, 86_400_000).unwrap();

        let revoked_invite = initialized
            .authority
            .create_invite(now_ms, 60_000, Vec::new())
            .unwrap();
        let revoked = join_local(
            revoked_dir.path(),
            revoked_invite.expose_secret(),
            "revoked",
            now_ms,
        )
        .unwrap();
        let revoked_credential = initialized
            .authority
            .admit_first(
                revoked.credential.as_bytes(),
                revoked.device.spki(),
                now_ms,
                86_400_000,
            )
            .unwrap();

        let non_root_invite = initialized
            .authority
            .create_invite(now_ms, 60_000, Vec::new())
            .unwrap();
        let non_root = join_local(
            non_root_dir.path(),
            non_root_invite.expose_secret(),
            "non-root",
            now_ms,
        )
        .unwrap();
        let non_root_credential = initialized
            .authority
            .admit_first(
                non_root.credential.as_bytes(),
                non_root.device.spki(),
                now_ms,
                86_400_000,
            )
            .unwrap();
        let stale_authority = RootAuthority::load(root_dir.path()).unwrap();
        initialized.authority.revoke(revoked.device.spki()).unwrap();

        let root_spki = initialized.authority.root_spki().to_vec();
        let root = Arc::new(LocalIdentity::new(
            Arc::new(initialized.device),
            root_spki.clone(),
            initialized.credential.as_bytes().to_vec(),
            "root".into(),
            root_dir.path().to_path_buf(),
            Some(Arc::new(stale_authority)),
        ));
        let revoked = Arc::new(LocalIdentity::new(
            Arc::new(revoked.device),
            root_spki.clone(),
            revoked_credential.as_bytes().to_vec(),
            "revoked".into(),
            revoked_dir.path().to_path_buf(),
            None,
        ));
        let non_root = Arc::new(LocalIdentity::new(
            Arc::new(non_root.device),
            root_spki,
            non_root_credential.as_bytes().to_vec(),
            "non-root".into(),
            non_root_dir.path().to_path_buf(),
            None,
        ));

        let socket = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = socket.local_addr().unwrap();
        let root_side = async {
            let tcp = timed_accept(&socket).await;
            accept(tcp, root, now_ms).await
        };
        let (root_result, close) = bounded(async {
            tokio::join!(
                root_side,
                raw_dial_receiving_refusal(address, revoked.clone())
            )
        })
        .await;
        assert_eq!(root_result.err(), Some(HandshakeError::Revoked));
        assert_admission_close(close);

        let (non_root_result, revoked_result) = handshake_results(non_root, revoked, now_ms).await;
        assert!(non_root_result.is_ok());
        assert!(revoked_result.is_ok());
    }

    #[tokio::test]
    async fn first_credential_cache_rejects_reuse_survives_restart_and_prunes_after_expiry() {
        const SKEW_MS: u64 = 5 * 60 * 1000;
        let now_ms = 1_000_000;
        let root_dir = TempDir::new("first-root");
        let first_a_dir = TempDir::new("first-a");
        let first_b_dir = TempDir::new("first-b");
        let member_dir = TempDir::new("first-member");
        let mut initialized =
            RootAuthority::init(root_dir.path(), "root", now_ms, 86_400_000).unwrap();

        let first_invite = initialized
            .authority
            .create_invite(now_ms, 1_000, Vec::new())
            .unwrap();
        let first_a = join_local(
            first_a_dir.path(),
            first_invite.expose_secret(),
            "first-a",
            now_ms,
        )
        .unwrap();
        let first_b = join_local(
            first_b_dir.path(),
            first_invite.expose_secret(),
            "first-b",
            now_ms,
        )
        .unwrap();

        let member_invite = initialized
            .authority
            .create_invite(now_ms, 60_000, Vec::new())
            .unwrap();
        let member = join_local(
            member_dir.path(),
            member_invite.expose_secret(),
            "member",
            now_ms,
        )
        .unwrap();
        let member_credential = initialized
            .authority
            .admit_first(
                member.credential.as_bytes(),
                member.device.spki(),
                now_ms,
                86_400_000,
            )
            .unwrap();

        let root_spki = initialized.authority.root_spki().to_vec();
        let root_presentation = initialized.credential.as_bytes().to_vec();
        let root = Arc::new(LocalIdentity::new(
            Arc::new(initialized.device),
            root_spki.clone(),
            root_presentation.clone(),
            "root".into(),
            root_dir.path().to_path_buf(),
            Some(Arc::new(initialized.authority)),
        ));
        let first_a = Arc::new(LocalIdentity::new(
            Arc::new(first_a.device),
            root_spki.clone(),
            first_a.credential.as_bytes().to_vec(),
            "first-a".into(),
            first_a_dir.path().to_path_buf(),
            None,
        ));
        let first_b = Arc::new(LocalIdentity::new(
            Arc::new(first_b.device),
            root_spki.clone(),
            first_b.credential.as_bytes().to_vec(),
            "first-b".into(),
            first_b_dir.path().to_path_buf(),
            None,
        ));
        let member = Arc::new(LocalIdentity::new(
            Arc::new(member.device),
            root_spki.clone(),
            member_credential.as_bytes().to_vec(),
            "member".into(),
            member_dir.path().to_path_buf(),
            None,
        ));

        establish(root.clone(), first_a.clone(), now_ms).await;
        #[cfg(unix)]
        for file in [
            root_dir.path().join(FIRST_SEEN_FILE),
            identity::sibling_lock_path(root_dir.path(), FIRST_SEEN_LOCK_KIND).unwrap(),
        ] {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{} must be owner-only", file.display());
        }

        let restarted_root = Arc::new(LocalIdentity::new(
            Arc::new(identity::DeviceIdentity::load(root_dir.path()).unwrap()),
            root_spki,
            root_presentation,
            "root".into(),
            root_dir.path().to_path_buf(),
            Some(Arc::new(RootAuthority::load(root_dir.path()).unwrap())),
        ));
        establish(restarted_root.clone(), first_a, now_ms).await;

        let socket = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = socket.local_addr().unwrap();
        let listener_side = async {
            let tcp = timed_accept(&socket).await;
            accept(tcp, restarted_root.clone(), now_ms).await
        };
        let (listener, close) = bounded(async {
            tokio::join!(listener_side, raw_dial_receiving_refusal(address, first_b))
        })
        .await;
        assert_eq!(listener.err(), Some(HandshakeError::InviteReused));
        assert_admission_close(close);

        establish(restarted_root, member, now_ms + 1_000 + SKEW_MS).await;
        let cache: serde_json::Value = serde_json::from_slice(
            &std::fs::read(root_dir.path().join("mesh-first-seen.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(cache["entries"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn first_seen_cannot_recreate_the_mesh_after_leave_wins() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        let mut root = RootAuthority::load(pair.root.identity_dir()).unwrap();
        let invite = root.create_invite(now_ms, 60_000, Vec::new()).unwrap();
        let dir = TempDir::new("first-seen-after-leave");
        let first = join_local(dir.path(), invite.expose_secret(), "first", now_ms).unwrap();
        let verified = identity::verify(
            root.root_spki(),
            Some(first.credential.as_bytes()),
            first.device.spki(),
            now_ms,
        )
        .unwrap();

        // Authentication completed in memory; leave wins before first-seen I/O.
        let path = pair.member.identity_dir();
        let lock = identity::RegistryLock::acquire(path).unwrap();
        identity::forget_mesh(path, &lock).unwrap();
        drop(lock);
        let result = check_first_seen(path, &verified, now_ms);
        assert!(
            !path.exists(),
            "first-seen resurrected the removed mesh directory"
        );
        assert_eq!(result, Err(HandshakeError::Io));
    }

    #[test]
    fn concurrent_first_presentations_cannot_both_claim_one_invite() {
        let dir = TempDir::new("concurrent-first-cache");
        std::fs::create_dir(dir.path()).unwrap();
        let pair = MemberPair::new(1_000_000);
        let invite_id = [7u8; 16];
        let first_a = identity::VerifiedMember {
            spki: pair.root.device_spki().to_vec(),
            name: "a".into(),
            not_after: 2_000_000,
            kind: CredentialKind::First,
            invite_id: Some(invite_id),
            invite_not_after: Some(2_000_000),
            invite_delegate_spki: None,
        };
        let first_b = identity::VerifiedMember {
            spki: pair.member.device_spki().to_vec(),
            name: "b".into(),
            not_after: 2_000_000,
            kind: CredentialKind::First,
            invite_id: Some(invite_id),
            invite_not_after: Some(2_000_000),
            invite_delegate_spki: None,
        };
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let results = std::thread::scope(|scope| {
            let path = dir.path();
            let a_barrier = barrier.clone();
            let a = scope.spawn(move || {
                a_barrier.wait();
                check_first_seen(path, &first_a, 1_000_000)
            });
            let b_barrier = barrier.clone();
            let b = scope.spawn(move || {
                b_barrier.wait();
                check_first_seen(path, &first_b, 1_000_000)
            });
            barrier.wait();
            [a.join().unwrap(), b.join().unwrap()]
        });
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|result| **result == Err(HandshakeError::InviteReused))
                .count(),
            1,
        );
    }

    #[tokio::test]
    async fn membership_refusals_are_typed_locally_and_fixed_on_the_wire_in_both_roles() {
        const SKEW_MS: u64 = 5 * 60 * 1000;
        let issued_at = 1_000_000;
        let pair = MemberPair::new(issued_at);
        let short = MemberPair::new_with_member_validity(issued_at, 1_000);
        let future =
            MemberPair::new_with_member_issued_at(issued_at, issued_at + SKEW_MS + 1, 86_400_000);
        let foreign_dir = TempDir::new("foreign");
        let foreign =
            RootAuthority::init(foreign_dir.path(), "foreign", issued_at, 86_400_000).unwrap();
        let foreign_identity = Arc::new(LocalIdentity::new(
            Arc::new(foreign.device),
            pair.root.root_spki.clone(),
            foreign.credential.as_bytes().to_vec(),
            "foreign".into(),
            foreign_dir.path().to_path_buf(),
            None,
        ));

        let cases = vec![
            (
                "no credential",
                with_presentation(&pair.member, Vec::new()),
                pair.root.clone(),
                issued_at,
                VerifyError::Malformed,
            ),
            (
                "foreign mesh",
                foreign_identity,
                pair.root.clone(),
                issued_at,
                VerifyError::WrongMesh,
            ),
            (
                "expired",
                short.member.clone(),
                Arc::new(LocalIdentity::new(
                    short.root.device.clone(),
                    short.root.root_spki.clone(),
                    short.root.presentation.clone(),
                    "root".into(),
                    short.root.identity_dir.clone(),
                    None,
                )),
                issued_at + 1_000 + SKEW_MS,
                VerifyError::Expired,
            ),
            (
                "not yet valid",
                future.member.clone(),
                future.root.clone(),
                issued_at,
                VerifyError::NotYetValid,
            ),
            (
                "TLS SPKI mismatch",
                with_presentation(&pair.member, pair.root.presentation.clone()),
                pair.root.clone(),
                issued_at,
                VerifyError::KeyMismatch,
            ),
        ];

        for (label, invalid, verifier, now_ms, expected) in cases {
            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let address = listener.local_addr().unwrap();
            let listener_side = async {
                let tcp = timed_accept(&listener).await;
                accept(tcp, verifier.clone(), now_ms).await
            };
            let (listener_result, close) = bounded(async {
                tokio::join!(
                    listener_side,
                    raw_dial_receiving_refusal(address, invalid.clone())
                )
            })
            .await;
            assert_eq!(
                listener_result.err(),
                Some(HandshakeError::NotAMember(expected)),
                "dialer case: {label}",
            );
            assert_admission_close(close);

            let (production_listener, production_dialer) =
                handshake_results(invalid.clone(), verifier.clone(), now_ms).await;
            assert_eq!(
                production_listener.err(),
                Some(HandshakeError::Protocol),
                "refused production listener admitted: {label}",
            );
            assert_eq!(
                production_dialer.err(),
                Some(HandshakeError::NotAMember(expected)),
                "production listener case: {label}",
            );

            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let address = listener.local_addr().unwrap();
            let listener_side = raw_listener_receiving_refusal(listener, invalid);
            let dialer_side = async {
                let tcp = timed_connect(address).await;
                dial(tcp, verifier, None, now_ms).await
            };
            let (close, dialer_result) =
                bounded(async { tokio::join!(listener_side, dialer_side) }).await;
            assert_eq!(
                dialer_result.err(),
                Some(HandshakeError::NotAMember(expected)),
                "listener case: {label}",
            );
            assert_admission_close(close);
        }
    }

    #[tokio::test]
    async fn expired_member_is_renewal_only_at_the_root_and_refused_elsewhere() {
        const SKEW_MS: u64 = 5 * 60 * 1000;
        let issued_at = 1_000_000;
        let short = MemberPair::new_with_member_validity(issued_at, 1_000);
        let expired_at = issued_at + 1_000 + SKEW_MS;

        let (listener, dialer) =
            handshake_results(short.root.clone(), short.member.clone(), expired_at).await;
        let listener = listener.expect("root admits an expired member for renewal");
        assert!(
            listener.admitted.renewal_only,
            "expired member at the root must be renewal-only"
        );
        assert_eq!(listener.admitted.kind, CredentialKind::Member);
        let dialer = dialer.expect("expired member finishes the handshake at the root");
        assert!(
            !dialer.admitted.renewal_only,
            "the root's own credential is still valid"
        );

        let non_root = Arc::new(LocalIdentity::new(
            short.root.device.clone(),
            short.root.root_spki.clone(),
            short.root.presentation.clone(),
            "root".into(),
            short.root.identity_dir.clone(),
            None,
        ));
        let (listener, _) = handshake_results(non_root, short.member.clone(), expired_at).await;
        assert_eq!(
            listener.err(),
            Some(HandshakeError::NotAMember(VerifyError::Expired)),
            "non-root must still refuse an expired member"
        );

        let first_dir = TempDir::new("expired-first");
        let root_dir = TempDir::new("expired-first-root");
        let mut initialized =
            RootAuthority::init(root_dir.path(), "root", issued_at, 86_400_000).unwrap();
        let invite = initialized
            .authority
            .create_invite(issued_at, 60_000, Vec::new())
            .unwrap();
        let first =
            join_local(first_dir.path(), invite.expose_secret(), "first", issued_at).unwrap();
        let root = Arc::new(LocalIdentity::new(
            Arc::new(initialized.device),
            initialized.authority.root_spki().to_vec(),
            initialized.credential.as_bytes().to_vec(),
            "root".into(),
            root_dir.path().to_path_buf(),
            Some(Arc::new(initialized.authority)),
        ));
        let first = Arc::new(LocalIdentity::new(
            Arc::new(first.device),
            root.root_spki.clone(),
            first.credential.as_bytes().to_vec(),
            "first".into(),
            first_dir.path().to_path_buf(),
            None,
        ));
        let (listener, _) = handshake_results(root, first, issued_at + 60_000 + SKEW_MS).await;
        assert_eq!(
            listener.err(),
            Some(HandshakeError::NotAMember(VerifyError::DelegationExpired)),
            "expired First is refused even at the root"
        );
    }

    #[tokio::test]
    async fn expired_member_absent_from_the_registry_is_not_renewal_only() {
        const SKEW_MS: u64 = 5 * 60 * 1000;
        let issued_at = 1_000_000;
        let short = MemberPair::new_with_member_validity(issued_at, 1_000);
        let expired_at = issued_at + 1_000 + SKEW_MS;
        let path = short.root.identity_dir().join("mesh-registry.json");
        let mut registry: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        if let Some(members) = registry["members"].as_array_mut() {
            members.retain(|row| row["name"] != "member");
        }
        std::fs::write(&path, serde_json::to_vec(&registry).unwrap()).unwrap();
        let (listener, _) =
            handshake_results(short.root.clone(), short.member.clone(), expired_at).await;
        assert_eq!(
            listener.err(),
            Some(HandshakeError::NotAMember(VerifyError::Expired)),
            "expired Member missing from the registry must not be renewal-only"
        );
    }

    #[tokio::test]
    async fn tls_requires_a_client_identity_and_rejects_tls12() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);

        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server_side = async {
            let tcp = timed_accept(&listener).await;
            accept_tls(tcp, &pair.root, Instant::now() + Duration::from_secs(5)).await
        };
        let client_side = async {
            let provider = Arc::new(crate::intercom::mesh::pqc_kx::pqc_ring_provider());
            let verifier = Arc::new(UnknownEd25519Rpk {
                provider: provider.clone(),
                server_pin: None,
            });
            let config = ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&TLS13])
                .unwrap()
                .dangerous()
                .with_custom_certificate_verifier(verifier)
                .with_client_cert_resolver(Arc::new(NoLocalIdentity));
            let tcp = timed_connect(address).await;
            let mut stream = TlsConnector::from(Arc::new(config))
                .connect(ServerName::try_from("mesh.invalid").unwrap(), tcp)
                .await?;
            stream.write_all(b"probe").await?;
            let mut byte = [0u8; 1];
            stream.read_exact(&mut byte).await.map(|_| ())
        };
        let (server_result, client_result) =
            bounded(async { tokio::join!(server_side, client_side) }).await;
        assert_eq!(server_result.err(), Some(HandshakeError::Tls));
        assert!(client_result.is_err());

        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server_side = async {
            let tcp = timed_accept(&listener).await;
            accept_tls(tcp, &pair.root, Instant::now() + Duration::from_secs(5)).await
        };
        let client_side = async {
            let provider = Arc::new(crate::intercom::mesh::pqc_kx::pqc_ring_provider());
            let verifier = Arc::new(UnknownEd25519Rpk {
                provider: provider.clone(),
                server_pin: None,
            });
            let resolver = Arc::new(AlwaysResolvesClientRawPublicKeys::new(
                certified_key(&pair.member).unwrap(),
            ));
            let config = ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS12])
                .unwrap()
                .dangerous()
                .with_custom_certificate_verifier(verifier)
                .with_client_cert_resolver(resolver);
            let tcp = timed_connect(address).await;
            TlsConnector::from(Arc::new(config))
                .connect(ServerName::try_from("mesh.invalid").unwrap(), tcp)
                .await
        };
        let (server_result, client_result) =
            bounded(async { tokio::join!(server_side, client_side) }).await;
        assert_eq!(server_result.err(), Some(HandshakeError::Tls));
        assert!(client_result.is_err());
    }

    #[test]
    fn raw_key_verifier_rejects_x509_malformed_spki_extras_and_ocsp() {
        let pair = MemberPair::new(1_000_000);
        let verifier = UnknownEd25519Rpk {
            provider: Arc::new(crate::intercom::mesh::pqc_kx::pqc_ring_provider()),
            server_pin: None,
        };
        let valid = CertificateDer::from(pair.root.device_spki().to_vec());
        let x509 = CertificateDer::from(vec![0x30, 0x03, 0x02, 0x01, 0x01]);
        let mut truncated = pair.root.device_spki().to_vec();
        truncated.pop();
        let truncated = CertificateDer::from(truncated);
        let expected = TlsError::InvalidCertificate(CertificateError::BadEncoding);

        assert_eq!(verifier.check(&x509, &[]).unwrap_err(), expected);
        assert_eq!(verifier.check(&truncated, &[]).unwrap_err(), expected);
        assert_eq!(
            verifier
                .check(&valid, std::slice::from_ref(&valid))
                .unwrap_err(),
            expected,
        );
        let name = ServerName::try_from("mesh.invalid").unwrap();
        assert_eq!(
            ServerCertVerifier::verify_server_cert(
                &verifier,
                &valid,
                &[],
                &name,
                &[1],
                UnixTime::now(),
            )
            .unwrap_err(),
            expected,
        );
    }

    #[tokio::test]
    async fn repeated_connection_is_full_tls_without_tickets() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        let client = client_config(&pair.member).unwrap();
        let server = server_config(&pair.root).unwrap();
        assert_eq!(server.send_tls13_tickets, 0);
        assert_eq!(server.max_early_data_size, 0);
        assert!(!client.enable_early_data);
        let resumption = format!("{:?}", client.resumption);
        assert!(
            resumption.contains("NoClientSessionStorage"),
            "{resumption}"
        );
        assert!(resumption.contains("Disabled"), "{resumption}");
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        for _ in 0..2 {
            let listener_side = async {
                let tcp = timed_accept(&listener).await;
                accept_tls_with_config(tcp, server.clone(), Instant::now() + Duration::from_secs(5))
                    .await
                    .unwrap()
            };
            let dialer_side = async {
                let tcp = timed_connect(address).await;
                dial_tls_with_config(tcp, client.clone(), Instant::now() + Duration::from_secs(5))
                    .await
                    .unwrap()
            };
            let (mut listener_tls, mut dialer_tls) =
                bounded(async { tokio::join!(listener_side, dialer_side) }).await;
            assert_eq!(listener_tls.handshake_kind, HandshakeKind::Full);
            assert_eq!(dialer_tls.handshake_kind, HandshakeKind::Full);

            let server_exchange = async {
                let mut ping = [0u8; 4];
                listener_tls.stream.read_exact(&mut ping).await.unwrap();
                assert_eq!(&ping, b"ping");
                listener_tls.stream.write_all(b"pong").await.unwrap();
                listener_tls.stream.flush().await.unwrap();
            };
            let client_exchange = async {
                dialer_tls.stream.write_all(b"ping").await.unwrap();
                dialer_tls.stream.flush().await.unwrap();
                let mut pong = [0u8; 4];
                dialer_tls.stream.read_exact(&mut pong).await.unwrap();
                assert_eq!(&pong, b"pong");
            };
            bounded(async { tokio::join!(server_exchange, client_exchange) }).await;
            let tickets = match &dialer_tls.stream {
                TlsStream::Client(stream) => stream.get_ref().1.tls13_tickets_received(),
                TlsStream::Server(_) => unreachable!("dialer stream is client-side TLS"),
            };
            assert_eq!(tickets, 0);
        }
    }

    #[test]
    fn new_type_formatting_redacts_identity_and_presentation_material() {
        let pair = MemberPair::new(1_000_000);
        let identity_debug = format!("{:?}", pair.root);
        let identity_display = format!("{}", pair.root);
        for secret in [
            base64_encode(&pair.root.presentation),
            hex_encode(pair.root.device_spki()),
            format!("{:?}", pair.root.presentation),
            format!("{:?}", pair.root.device_spki()),
        ] {
            assert!(!identity_debug.contains(&secret));
            assert!(!identity_display.contains(&secret));
        }

        let key_bytes = b"key-byte-marker".to_vec();
        let admitted = Admitted {
            traffic: Default::default(),
            peer_spki: key_bytes.clone(),
            peer_name: "presentation-byte-marker".into(),
            kind: CredentialKind::First,
            credential_not_after: 123,
            direction: Direction::Inbound,
            renewal_only: false,
            presented: Vec::new(),
            tls_kx: "X25519MLKEM768".into(),
            wire2: false,
        };
        let debug = format!("{admitted:?}");
        let display = format!("{admitted}");
        for secret in [
            "key-byte-marker".to_string(),
            "presentation-byte-marker".to_string(),
            format!("{key_bytes:?}"),
        ] {
            assert!(!debug.contains(&secret));
            assert!(!display.contains(&secret));
        }

        let verified = identity::VerifiedMember {
            spki: key_bytes,
            name: "presentation-byte-marker".into(),
            not_after: 123,
            kind: CredentialKind::First,
            invite_id: Some([9u8; 16]),
            invite_not_after: Some(456),
            invite_delegate_spki: None,
        };
        let verified_debug = format!("{verified:?}");
        assert!(!verified_debug.contains("presentation-byte-marker"));
        assert!(!verified_debug.contains(&format!("{:?}", verified.spki)));
        assert!(!verified_debug.contains(&format!("{:?}", [9u8; 16])));

        for error in [
            HandshakeError::Tls,
            HandshakeError::NotAMember(VerifyError::BadSignature),
            HandshakeError::InviteReused,
            HandshakeError::Protocol,
        ] {
            let text = format!("{error:?} {error}");
            assert!(!text.contains("key-byte-marker"));
            assert!(!text.contains("presentation-byte-marker"));
        }
    }

    #[test]
    fn arbitration_keeps_the_same_physical_connection_at_both_ends() {
        let lower = [1u8];
        let higher = [2u8];

        assert_eq!(
            keep(&lower, &higher, Direction::Outbound, Direction::Inbound),
            Keep::First,
        );
        assert_eq!(
            keep(&higher, &lower, Direction::Inbound, Direction::Outbound),
            Keep::First,
        );
        assert_eq!(
            keep(&lower, &higher, Direction::Inbound, Direction::Outbound),
            Keep::Second,
        );
        assert_eq!(
            keep(&higher, &lower, Direction::Outbound, Direction::Inbound),
            Keep::Second,
        );

        assert_eq!(
            keep(&lower, &higher, Direction::Outbound, Direction::Outbound),
            Keep::Second,
        );
        assert_eq!(
            keep(&lower, &higher, Direction::Inbound, Direction::Inbound),
            Keep::Second,
        );
    }

    #[derive(Clone, Copy)]
    enum LenForm {
        Auto,
        U16,
        U64,
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_ws_frame(
        opcode: u8,
        payload: &[u8],
        fin: bool,
        rsv: u8,
        masked: bool,
        form: LenForm,
        announced: Option<u64>,
        include_payload: bool,
    ) -> Vec<u8> {
        let announced = announced.unwrap_or(payload.len() as u64);
        let mut first = opcode | rsv;
        if fin {
            first |= 0x80;
        }
        let mut frame = vec![first];
        let mask_bit = if masked { 0x80 } else { 0 };
        match form {
            LenForm::Auto if announced <= 125 => frame.push(mask_bit | announced as u8),
            LenForm::U16 | LenForm::Auto if announced <= u64::from(u16::MAX) => {
                frame.push(mask_bit | 126);
                frame.extend_from_slice(&(announced as u16).to_be_bytes());
            }
            LenForm::U64 | LenForm::Auto => {
                frame.push(mask_bit | 127);
                frame.extend_from_slice(&announced.to_be_bytes());
            }
            LenForm::U16 => {
                frame.push(mask_bit | 126);
                frame.extend_from_slice(&(announced as u16).to_be_bytes());
            }
        }
        let mask = [1_u8, 2, 3, 4];
        if masked {
            frame.extend_from_slice(&mask);
        }
        if include_payload {
            let mut payload = payload.to_vec();
            if masked {
                for (index, byte) in payload.iter_mut().enumerate() {
                    *byte ^= mask[index % 4];
                }
            }
            frame.extend_from_slice(&payload);
        }
        frame
    }

    fn hello_json(identity: &LocalIdentity) -> String {
        serde_json::to_string(&HelloOut {
            frame_type: "mesh_hello",
            v: 1,
            presentation: base64_encode(&identity.presentation),
            name: &identity.name,
        })
        .unwrap()
    }

    #[test]
    fn a_hello_under_the_longest_device_name_is_a_tenth_of_what_a_hello_may_be() {
        // Every byte of the name is one that JSON writes as two.
        let name = "\"".repeat(identity::MAX_DEVICE_NAME_BYTES);
        let root_dir = TempDir::new("longest-name-root");
        let member_dir = TempDir::new("longest-name-member");
        let mut mesh = RootAuthority::init(&root_dir.0, &name, 1_000, 100_000).unwrap();
        let token = mesh.authority.create_invite(1_000, 50_000, Vec::new()).unwrap();
        // The credential of an invite is the longest a device presents.
        join_local(&member_dir.0, token.expose_secret(), &name, 1_000).unwrap();
        for dir in [&root_dir.0, &member_dir.0] {
            let identity::MeshIdentity::Ready(loaded) = identity::load_mesh(dir) else {
                panic!("no identity in {}", dir.display());
            };
            let hello = hello_json(&LocalIdentity::from_loaded(*loaded));
            assert!(hello.len() <= HELLO_MAX_BYTES / 10, "{} bytes", hello.len());
        }
    }

    fn ready_json() -> String {
        serde_json::to_string(&ReadyOut {
            frame_type: "mesh_ready",
            v: 1,
        })
        .unwrap()
    }

    fn padded_text(body: &str, size: usize) -> String {
        assert!(body.len() <= size);
        let mut text = body.to_string();
        text.push_str(&" ".repeat(size - body.len()));
        text
    }

    /// v2 only when the client offers it and the server echoes it: an older
    /// end, or a proxy that drops the header, leaves both on JSON.
    #[tokio::test]
    async fn the_wire_version_is_agreed_on_the_upgrade_or_stays_json() {
        let pair = MemberPair::new(1_000_000);
        for (offer, accept) in [(true, true), (true, false), (false, true), (false, false)] {
            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let address = listener.local_addr().unwrap();
            let server = async {
                let tcp = timed_accept(&listener).await;
                let deadline = Instant::now() + Duration::from_secs(5);
                let tls = accept_tls(tcp, &pair.root, deadline).await.unwrap();
                server_websocket_upgrade_on(tls.stream, "/", None, accept)
                    .await
                    .unwrap()
            };
            let client = async {
                let tcp = timed_connect(address).await;
                let deadline = Instant::now() + Duration::from_secs(5);
                let tls = dial_tls(tcp, &pair.member, deadline).await.unwrap();
                let tickets = Arc::new(AtomicU32::new(tls.tickets_received));
                client_websocket_upgrade_on(tls.stream, tickets, "/", "mesh.invalid", offer)
                    .await
                    .unwrap()
                    .0
            };
            let (server, client) = tokio::join!(server, client);
            assert_eq!(client.wire2, offer && accept, "{offer} {accept}");
            assert_eq!(server.wire2, offer && accept, "{offer} {accept}");
        }
    }

    async fn paired_pre_websockets(pair: &MemberPair) -> (PreWebSocket, PreWebSocket) {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server_identity = pair.root.clone();
        let client_identity = pair.member.clone();
        let server = async move {
            let tcp = timed_accept(&listener).await;
            let tls = accept_tls(
                tcp,
                &server_identity,
                Instant::now() + Duration::from_secs(5),
            )
            .await
            .unwrap();
            server_websocket_upgrade(tls.stream, false).await.unwrap()
        };
        let client = async move {
            let tcp = timed_connect(address).await;
            let tls = dial_tls(
                tcp,
                &client_identity,
                Instant::now() + Duration::from_secs(5),
            )
            .await
            .unwrap();
            client_websocket_upgrade(tls.stream, Arc::new(AtomicU32::new(tls.tickets_received)), false)
                .await
                .unwrap()
        };
        bounded(async { tokio::join!(client, server) }).await
    }

    fn codec_reason() -> Option<&'static str> {
        CODEC_REJECT.with(|slot| slot.get())
    }

    async fn read_http_head(tls: &mut TlsStream<TcpStream>) -> Vec<u8> {
        let mut head = Vec::new();
        let mut buf = [0_u8; 512];
        loop {
            let n = tokio::time::timeout(Duration::from_secs(2), tls.read(&mut buf))
                .await
                .expect("http head stalled")
                .unwrap();
            if n == 0 {
                break;
            }
            head.extend_from_slice(&buf[..n]);
            if head.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        head
    }

    fn request_websocket_key(head: &[u8]) -> String {
        let text = String::from_utf8_lossy(head);
        for line in text.lines() {
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("sec-websocket-key") {
                    return value.trim().to_string();
                }
            }
        }
        panic!("missing Sec-WebSocket-Key in {}", text);
    }

    fn switching_response(version: &str, extra: &str, key: &str) -> String {
        let accept = tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes());
        format!(
            "{version} 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\n{extra}\r\n"
        )
    }

    #[tokio::test]
    async fn pre_admission_codec_refuses_illegal_frames_in_both_roles() {
        let pair = MemberPair::new(1_000_000);
        type FrameCase = (&'static str, &'static str, fn(bool) -> Vec<u8>);
        let cases: &[FrameCase] = &[
            ("rsv1", "rsv1", |masked| {
                encode_ws_frame(0x1, b"hello", true, 0x40, masked, LenForm::Auto, None, true)
            }),
            ("rsv2", "rsv2", |masked| {
                encode_ws_frame(0x1, b"hello", true, 0x20, masked, LenForm::Auto, None, true)
            }),
            ("rsv3", "rsv3", |masked| {
                encode_ws_frame(0x1, b"hello", true, 0x10, masked, LenForm::Auto, None, true)
            }),
            ("fin", "fin", |masked| {
                encode_ws_frame(0x1, b"hello", false, 0, masked, LenForm::Auto, None, true)
            }),
            ("continuation", "continuation", |masked| {
                encode_ws_frame(0x0, b"hello", true, 0, masked, LenForm::Auto, None, true)
            }),
            ("nonminimal-16", "nonminimal-16", |masked| {
                encode_ws_frame(0x1, b"x", true, 0, masked, LenForm::U16, Some(1), true)
            }),
            ("nonminimal-64", "nonminimal-64", |masked| {
                encode_ws_frame(0x1, b"x", true, 0, masked, LenForm::U64, Some(1), true)
            }),
            ("len-msb", "len-msb", |masked| {
                encode_ws_frame(
                    0x1,
                    &[],
                    true,
                    0,
                    masked,
                    LenForm::U64,
                    Some(1_u64 << 63),
                    false,
                )
            }),
            ("utf8", "utf8", |masked| {
                encode_ws_frame(
                    0x1,
                    &[0xff, 0xfe],
                    true,
                    0,
                    masked,
                    LenForm::Auto,
                    None,
                    true,
                )
            }),
            ("control", "control", |masked| {
                encode_ws_frame(
                    0x8,
                    &[0; 126],
                    true,
                    0,
                    masked,
                    LenForm::U16,
                    Some(126),
                    true,
                )
            }),
            ("opcode", "opcode", |masked| {
                encode_ws_frame(0x3, b"hello", true, 0, masked, LenForm::Auto, None, true)
            }),
            ("close-payload", "close-payload", |masked| {
                encode_ws_frame(0x8, &[0x00], true, 0, masked, LenForm::Auto, None, true)
            }),
        ];
        for (name, reason, build) in cases {
            CODEC_REJECT.with(|slot| slot.set(None));
            let (mut dialer, mut listener) = paired_pre_websockets(&pair).await;
            tokio::time::timeout(Duration::from_secs(2), dialer.write_raw(&build(true)))
                .await
                .unwrap()
                .unwrap();
            let error = tokio::time::timeout(Duration::from_secs(2), listener.next())
                .await
                .unwrap()
                .err();
            assert_eq!(error, Some(HandshakeError::Protocol), "listener {name}");
            assert_eq!(codec_reason(), Some(*reason), "listener {name} reason");

            CODEC_REJECT.with(|slot| slot.set(None));
            let (mut dialer, mut listener) = paired_pre_websockets(&pair).await;
            tokio::time::timeout(Duration::from_secs(2), listener.write_raw(&build(false)))
                .await
                .unwrap()
                .unwrap();
            let error = tokio::time::timeout(Duration::from_secs(2), dialer.next())
                .await
                .unwrap()
                .err();
            assert_eq!(error, Some(HandshakeError::Protocol), "dialer {name}");
            assert_eq!(codec_reason(), Some(*reason), "dialer {name} reason");
        }

        CODEC_REJECT.with(|slot| slot.set(None));
        let (mut dialer, mut listener) = paired_pre_websockets(&pair).await;
        tokio::time::timeout(
            Duration::from_secs(2),
            dialer.write_raw(&encode_ws_frame(
                0x1,
                b"hello",
                true,
                0,
                false,
                LenForm::Auto,
                None,
                true,
            )),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), listener.next())
                .await
                .unwrap()
                .err(),
            Some(HandshakeError::Protocol)
        );
        assert_eq!(codec_reason(), Some("mask"));

        CODEC_REJECT.with(|slot| slot.set(None));
        let (mut dialer, mut listener) = paired_pre_websockets(&pair).await;
        tokio::time::timeout(
            Duration::from_secs(2),
            listener.write_raw(&encode_ws_frame(
                0x1,
                b"hello",
                true,
                0,
                true,
                LenForm::Auto,
                None,
                true,
            )),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), dialer.next())
                .await
                .unwrap()
                .err(),
            Some(HandshakeError::Protocol)
        );
        assert_eq!(codec_reason(), Some("mask"));
    }

    #[tokio::test]
    async fn hello_and_ready_accept_16384_and_refuse_16385_and_64bit_under_cap() {
        let pair = MemberPair::new(1_000_000);
        let hello = padded_text(&hello_json(&pair.member), 16_384);
        let ready = padded_text(&ready_json(), 16_384);
        let (mut dialer, mut listener) = paired_pre_websockets(&pair).await;
        tokio::time::timeout(
            Duration::from_secs(2),
            dialer.write_raw(&encode_ws_frame(
                0x1,
                hello.as_bytes(),
                true,
                0,
                true,
                LenForm::U16,
                None,
                true,
            )),
        )
        .await
        .unwrap()
        .unwrap();
        let received = tokio::time::timeout(
            Duration::from_secs(2),
            receive_hello(&mut listener, Instant::now() + Duration::from_secs(2)),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(received, pair.member.presentation);

        tokio::time::timeout(
            Duration::from_secs(2),
            listener.write_raw(&encode_ws_frame(
                0x1,
                hello_json(&pair.root).as_bytes(),
                true,
                0,
                false,
                LenForm::Auto,
                None,
                true,
            )),
        )
        .await
        .unwrap()
        .unwrap();
        receive_hello(&mut dialer, Instant::now() + Duration::from_secs(2))
            .await
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(2),
            dialer.write_raw(&encode_ws_frame(
                0x1,
                ready.as_bytes(),
                true,
                0,
                true,
                LenForm::U16,
                None,
                true,
            )),
        )
        .await
        .unwrap()
        .unwrap();
        receive_ready(&mut listener, Instant::now() + Duration::from_secs(2))
            .await
            .unwrap();

        CODEC_REJECT.with(|slot| slot.set(None));
        let (mut dialer, mut listener) = paired_pre_websockets(&pair).await;
        tokio::time::timeout(
            Duration::from_secs(2),
            dialer.write_raw(&encode_ws_frame(
                0x1,
                &[],
                true,
                0,
                true,
                LenForm::U16,
                Some(16_385),
                false,
            )),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), listener.next())
                .await
                .unwrap()
                .err(),
            Some(HandshakeError::Protocol)
        );
        assert_eq!(codec_reason(), Some("oversize"));

        CODEC_REJECT.with(|slot| slot.set(None));
        let (mut dialer, mut listener) = paired_pre_websockets(&pair).await;
        tokio::time::timeout(
            Duration::from_secs(2),
            listener.write_raw(&encode_ws_frame(
                0x1,
                ready.as_bytes(),
                true,
                0,
                false,
                LenForm::U16,
                Some(16_385),
                false,
            )),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), dialer.next())
                .await
                .unwrap()
                .err(),
            Some(HandshakeError::Protocol)
        );
        assert_eq!(codec_reason(), Some("oversize"));

        CODEC_REJECT.with(|slot| slot.set(None));
        let (mut dialer, mut listener) = paired_pre_websockets(&pair).await;
        tokio::time::timeout(
            Duration::from_secs(2),
            dialer.write_raw(&encode_ws_frame(
                0x1,
                hello.as_bytes(),
                true,
                0,
                true,
                LenForm::U64,
                Some(16_384),
                true,
            )),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), listener.next())
                .await
                .unwrap()
                .err(),
            Some(HandshakeError::Protocol)
        );
        assert_eq!(codec_reason(), Some("nonminimal-64"));
    }

    #[tokio::test]
    async fn dialer_refuses_illegal_upgrade_responses() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        for label in [
            "wrong-accept",
            "missing-accept",
            "not-101",
            "http10",
            "subprotocol",
            "extensions",
        ] {
            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let address = listener.local_addr().unwrap();
            let server_identity = pair.root.clone();
            let server = async move {
                let tcp = timed_accept(&listener).await;
                let mut tls = accept_tls(
                    tcp,
                    &server_identity,
                    Instant::now() + Duration::from_secs(5),
                )
                .await
                .unwrap()
                .stream;
                let head = read_http_head(&mut tls).await;
                let key = request_websocket_key(&head);
                let accept =
                    tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes());
                let response = match label {
                    "wrong-accept" => switching_response(
                        "HTTP/1.1",
                        "",
                        "AAAAAAAAAAAAAAAAAAAAAA==",
                    ),
                    "missing-accept" => {
                        "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n"
                            .into()
                    }
                    "not-101" => format!(
                        "HTTP/1.1 200 OK\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                    ),
                    "http10" => switching_response("HTTP/1.0", "", &key),
                    "subprotocol" => switching_response(
                        "HTTP/1.1",
                        "Sec-WebSocket-Protocol: other\r\n",
                        &key,
                    ),
                    "extensions" => switching_response(
                        "HTTP/1.1",
                        "Sec-WebSocket-Extensions: permessage-deflate\r\n",
                        &key,
                    ),
                    _ => unreachable!(),
                };
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    tls.write_all(response.as_bytes()),
                )
                .await;
                let _ = tls.flush().await;
                tokio::time::sleep(Duration::from_millis(50)).await;
            };
            let dialer = async {
                let tcp = timed_connect(address).await;
                dial(tcp, pair.member.clone(), None, now_ms).await
            };
            let (_, dialer_result) = bounded(async { tokio::join!(server, dialer) }).await;
            assert_eq!(
                dialer_result.err(),
                Some(HandshakeError::Protocol),
                "{label}"
            );
        }
    }

    #[tokio::test]
    async fn listener_refuses_invalid_websocket_key_and_oversized_http_head() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        for key in ["!", "AAAA"] {
            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let address = listener.local_addr().unwrap();
            let server_identity = pair.root.clone();
            let server = tokio::spawn(async move {
                let tcp = timed_accept(&listener).await;
                accept(tcp, server_identity, now_ms).await
            });
            let tcp = timed_connect(address).await;
            let mut tls = dial_tls(tcp, &pair.member, Instant::now() + Duration::from_secs(5))
                .await
                .unwrap()
                .stream;
            let request = format!(
                "GET / HTTP/1.1\r\nHost: mesh.invalid\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {key}\r\n\r\n"
            );
            tls.write_all(request.as_bytes()).await.unwrap();
            tls.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert!(
                server.is_finished(),
                "invalid WebSocket key {key} was not refused promptly"
            );
            assert_eq!(
                server.await.unwrap().err(),
                Some(HandshakeError::Protocol),
                "key {key}"
            );
            drop(tls);
        }

        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server_identity = pair.root.clone();
        let server = tokio::spawn(async move {
            let tcp = timed_accept(&listener).await;
            accept(tcp, server_identity, now_ms).await
        });
        let tcp = timed_connect(address).await;
        let mut tls = dial_tls(tcp, &pair.member, Instant::now() + Duration::from_secs(5))
            .await
            .unwrap()
            .stream;
        let pad = "a".repeat(16_400);
        let request = format!(
            "GET / HTTP/1.1\r\nHost: mesh.invalid\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAAAA==\r\nX-Pad: {pad}\r\n\r\n"
        );
        tls.write_all(request.as_bytes()).await.unwrap();
        tls.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            server.is_finished(),
            "oversized HTTP head was buffered instead of refused"
        );
        let server_result = server.await.unwrap();
        assert_ne!(server_result.as_ref().err(), Some(&HandshakeError::Timeout));
        assert!(server_result.is_err(), "oversized HTTP head was admitted");
        drop(tls);
    }

    #[tokio::test]
    async fn dialer_refuses_oversized_upgrade_response_promptly() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server_identity = pair.root.clone();
        let server = tokio::spawn(async move {
            let tcp = timed_accept(&listener).await;
            let mut tls = accept_tls(
                tcp,
                &server_identity,
                Instant::now() + Duration::from_secs(5),
            )
            .await
            .unwrap()
            .stream;
            let head = read_http_head(&mut tls).await;
            let key = request_websocket_key(&head);
            let accept =
                tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes());
            let pad = "a".repeat(17_000);
            let response = format!(
                "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\nX-Pad: {pad}\r\n\r\n"
            );
            let _ =
                tokio::time::timeout(Duration::from_secs(2), tls.write_all(response.as_bytes()))
                    .await;
            let _ = tls.flush().await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        });
        let member = pair.member.clone();
        let dialer = tokio::spawn(async move {
            let tcp = timed_connect(address).await;
            dial(tcp, member, None, now_ms).await
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(
            dialer.is_finished(),
            "oversized 101 response was buffered instead of refused"
        );
        let result = bounded(async { tokio::join!(server, dialer) }).await;
        let dialer_result = result.1.unwrap();
        assert_ne!(dialer_result.as_ref().err(), Some(&HandshakeError::Timeout));
        assert!(dialer_result.is_err(), "oversized 101 was admitted");
    }

    #[tokio::test]
    async fn listener_keeps_pipelined_post_admission_bytes() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server_identity = pair.root.clone();
        // The client must not close until the server has consumed the
        // pipelined frame: closing a socket with unread data makes Windows
        // send RST, which discards bytes still queued on the server side.
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let server = async move {
            let tcp = timed_accept(&listener).await;
            let mut established = accept(tcp, server_identity, now_ms)
                .await
                .expect("listener should admit pipelined peer");
            let message = tokio::time::timeout(Duration::from_secs(2), established.stream.next())
                .await
                .expect("pipelined application frame stalled")
                .unwrap()
                .unwrap();
            let _ = done_tx.send(());
            message
        };
        let member = pair.member.clone();
        let client = async move {
            let tcp = timed_connect(address).await;
            let mut tls = dial_tls(tcp, &member, Instant::now() + Duration::from_secs(5))
                .await
                .unwrap()
                .stream;
            let key = tokio_tungstenite::tungstenite::handshake::client::generate_key();
            let request = format!(
                "GET / HTTP/1.1\r\nHost: mesh.invalid\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {key}\r\n\r\n"
            );
            let hello = encode_ws_frame(
                0x1,
                hello_json(&member).as_bytes(),
                true,
                0,
                true,
                LenForm::Auto,
                None,
                true,
            );
            let ready = encode_ws_frame(
                0x1,
                ready_json().as_bytes(),
                true,
                0,
                true,
                LenForm::Auto,
                None,
                true,
            );
            let app = encode_ws_frame(
                0x2,
                &vec![0x5a; 20_000],
                true,
                0,
                true,
                LenForm::U16,
                None,
                true,
            );
            let mut blob = request.into_bytes();
            blob.extend_from_slice(&hello);
            blob.extend_from_slice(&ready);
            blob.extend_from_slice(&app);
            tls.write_all(&blob).await.unwrap();
            tls.flush().await.unwrap();
            let mut discard = vec![0_u8; 4096];
            let _ = tokio::time::timeout(Duration::from_secs(2), tls.read(&mut discard)).await;
            let _ = done_rx.await;
        };
        let (message, ()) = bounded(async { tokio::join!(server, client) }).await;
        assert_eq!(message, Message::Binary(vec![0x5a; 20_000].into()));
    }

    #[tokio::test]
    async fn dialer_keeps_pipelined_hello_and_later_application_frame() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server_identity = pair.root.clone();
        let server = async move {
            let tcp = timed_accept(&listener).await;
            let mut tls = accept_tls(
                tcp,
                &server_identity,
                Instant::now() + Duration::from_secs(5),
            )
            .await
            .unwrap()
            .stream;
            let head = read_http_head(&mut tls).await;
            let key = request_websocket_key(&head);
            let mut response = switching_response("HTTP/1.1", "", &key).into_bytes();
            response.extend_from_slice(&encode_ws_frame(
                0x1,
                hello_json(&server_identity).as_bytes(),
                true,
                0,
                false,
                LenForm::Auto,
                None,
                true,
            ));
            response.extend_from_slice(&encode_ws_frame(
                0x2,
                b"post-admission",
                true,
                0,
                false,
                LenForm::Auto,
                None,
                true,
            ));
            tls.write_all(&response).await.unwrap();
            tls.flush().await.unwrap();
            let mut drain = vec![0_u8; 8192];
            let _ = tokio::time::timeout(Duration::from_secs(2), tls.read(&mut drain)).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        };
        let dialer = async {
            let tcp = timed_connect(address).await;
            dial(tcp, pair.member.clone(), None, now_ms).await.unwrap()
        };
        let (_, mut established) = bounded(async { tokio::join!(server, dialer) }).await;
        let message = tokio::time::timeout(Duration::from_secs(2), established.stream.next())
            .await
            .expect("post-admission frame stalled")
            .unwrap()
            .unwrap();
        assert_eq!(message, Message::Binary(b"post-admission".to_vec().into()));
    }

    #[tokio::test]
    async fn mesh_handshake_negotiates_x25519mlkem768() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();

        let server_side = async {
            let tcp = timed_accept(&listener).await;
            accept(tcp, pair.root.clone(), now_ms).await.unwrap()
        };
        let client_side = async {
            let tcp = timed_connect(address).await;
            dial(tcp, pair.member.clone(), None, now_ms).await.unwrap()
        };
        let (server, client) = bounded(async { tokio::join!(server_side, client_side) }).await;
        assert_eq!(server.admitted.tls_kx, "X25519MLKEM768");
        assert_eq!(client.admitted.tls_kx, "X25519MLKEM768");
    }

    #[tokio::test]
    async fn relay_handshake_negotiates_x25519mlkem768() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        let relay_device = &pair.root.device;
        let relay_pin = identity::mesh_id(relay_device.spki());
        let server_cfg = rpk_server_config(device_key(relay_device).unwrap()).unwrap();

        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);

        let server_side = async {
            let tcp = timed_accept(&listener).await;
            let tls = RelayTls::accept(tcp, server_cfg, deadline).await.unwrap();
            let kx = tls.tls_kx().to_string();
            let pre = tls.upgrade(deadline, None).await.unwrap();
            let _ws = pre.into_established().await;
            kx
        };
        let client_side = async {
            let tcp = timed_connect(address).await;
            let socket = dial_pinned_relay_with_kx(
                tcp,
                &pair.member.device,
                relay_pin,
                "relay.invalid",
                deadline,
                false,
            )
            .await
            .unwrap();
            socket.tls_kx
        };
        let (server_kx, client_kx) =
            bounded(async { tokio::join!(server_side, client_side) }).await;
        assert_eq!(server_kx, "X25519MLKEM768");
        assert_eq!(client_kx, "X25519MLKEM768");
    }

    #[tokio::test]
    async fn mesh_tls_falls_back_to_x25519_for_classical_peer() {
        let now_ms = 1_000_000;
        let pair = MemberPair::new(now_ms);
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);

        let server_side = async {
            let tcp = timed_accept(&listener).await;
            accept_tls(tcp, &pair.root, deadline).await.unwrap()
        };
        let client_side = async {
            let mut provider = crate::intercom::mesh::pqc_kx::pqc_ring_provider();
            provider.kx_groups = vec![rustls::crypto::ring::kx_group::X25519];
            let provider = Arc::new(provider);
            let verifier = Arc::new(UnknownEd25519Rpk {
                provider: provider.clone(),
                server_pin: None,
            });
            let resolver = Arc::new(AlwaysResolvesClientRawPublicKeys::new(
                certified_key(&pair.member).unwrap(),
            ));
            let config = ClientConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&TLS13])
                .unwrap()
                .dangerous()
                .with_custom_certificate_verifier(verifier)
                .with_client_cert_resolver(resolver);
            let tcp = timed_connect(address).await;
            dial_tls_with_config(tcp, Arc::new(config), deadline)
                .await
                .unwrap()
        };
        let (server, client) = bounded(async { tokio::join!(server_side, client_side) }).await;
        assert_eq!(server.tls_kx, "X25519");
        assert_eq!(client.tls_kx, "X25519");
    }
}
