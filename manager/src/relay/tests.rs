use super::serve::{self, Gate, Observer, Phase};

pub(crate) mod delivery_wire;
mod directory_push;
mod directory_revision;
mod directory_wire;
mod endpoint_wire;
mod flow_wire;
#[cfg(unix)]
pub(crate) mod external_endpoint_relay;
mod ohttp_lifecycle;
pub(crate) mod ohttp_wire;
mod policy_wire;
mod proxy_wire;
mod weak_wire;
mod wire2_wire;
use super::store::{
    sqlite::{relay_connect::Faults, SqliteStore},
    Policy,
};
use crate::clock::Clock;
use crate::intercom::mesh::{
    handshake::{base64_encode, dial_relay_socket, HandshakeError, MeshStream},
    identity::{self, join_local, DeviceIdentity, InitializedMesh, RootAuthority},
};
use futures_util::{SinkExt, StreamExt};
use ring::{rand::SystemRandom, signature::Ed25519KeyPair};
use rustls::pki_types::PrivatePkcs8KeyDer;
use rustls::sign::CertifiedKey;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{timeout, Instant};
use tokio_tungstenite::tungstenite::Message;

pub(crate) const NOW: u64 = 1_000_000;
const VALIDITY: u64 = 100_000;
const TEST_LIMIT: Duration = Duration::from_secs(15);

pub(crate) struct TempDir(pub(crate) PathBuf);

impl TempDir {
    pub(crate) fn new() -> Self {
        let path = std::env::temp_dir().join(format!("relay-auth-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn independent_relay_key() -> Arc<CertifiedKey> {
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
    relay_key(pkcs8.as_ref().to_vec())
}

pub(super) fn independent_relay_identity() -> super::config::RelayIdentity {
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
    super::config::RelayIdentity::from_pkcs8(pkcs8.as_ref().to_vec()).unwrap()
}

fn relay_key(pkcs8: Vec<u8>) -> Arc<CertifiedKey> {
    let key = crate::intercom::mesh::pqc_kx::pqc_ring_provider()
        .key_provider
        .load_private_key(PrivatePkcs8KeyDer::from(pkcs8).into())
        .unwrap();
    Arc::new(CertifiedKey::new(
        vec![key.public_key().unwrap().as_ref().to_vec().into()],
        key,
    ))
}

fn store_policy(options: &serve::Options) -> Policy {
    let mut policy = Policy::default();
    policy.max_list_rows = options.list_rows.unwrap_or(policy.max_list_rows);
    policy
}

pub(crate) struct Fixture {
    stop: oneshot::Sender<()>,
    task: JoinHandle<std::io::Result<()>>,
    events: mpsc::Receiver<Phase>,
    accept_faults: mpsc::UnboundedSender<std::io::ErrorKind>,
    faults: Arc<Faults>,
    connect_grant_gate: Arc<Gate>,
    pub(crate) request_gate: Arc<Gate>,
    shutdown_gate: Arc<Gate>,
    pub(crate) write_gate: Arc<Gate>,
    pub(crate) lists: Arc<std::sync::atomic::AtomicU64>,
    pub(crate) lose_pushes: Arc<std::sync::atomic::AtomicU64>,
    pub(crate) db: PathBuf,
    pub(crate) clock: Clock,
    pub(crate) addr: SocketAddr,
    pub(crate) pin: [u8; 32],
    pub(crate) mesh: InitializedMesh,
    pub(crate) temp: TempDir,
}

impl Fixture {
    pub(crate) async fn start() -> Self {
        let (temp, mesh) = Self::mesh();
        let root = mesh.authority.root_spki().to_vec();
        let mut tenants = super::policy::EnrolledTenants::default();
        tenants.enroll(&root, identity::fingerprint(&root)).unwrap();
        Self::start_with(
            temp,
            mesh,
            vec![root],
            super::policy::RelayPolicy::new(
                super::policy::MemberAuthenticator,
                super::policy::InNetwork,
                tenants,
            ),
        )
        .await
    }

    pub(crate) fn mesh() -> (TempDir, InitializedMesh) {
        let temp = TempDir::new();
        let mesh = RootAuthority::init(&temp.0.join("mesh"), "machine", NOW, VALIDITY).unwrap();
        (temp, mesh)
    }

    async fn start_with<A, Z, T>(
        temp: TempDir,
        mesh: InitializedMesh,
        roots: Vec<Vec<u8>>,
        policy: super::policy::RelayPolicy<A, Z, T>,
    ) -> Self
    where
        A: super::policy::Authenticator,
        Z: super::policy::Authorizer,
        T: super::policy::TenantResolver,
    {
        Self::start_with_options(
            temp,
            mesh,
            roots,
            policy,
            serve::Options {
                plaintext_endpoints: true,
                ..Default::default()
            },
        )
        .await
    }

    pub(crate) async fn start_with_options<A, Z, T>(
        temp: TempDir,
        mesh: InitializedMesh,
        roots: Vec<Vec<u8>>,
        policy: super::policy::RelayPolicy<A, Z, T>,
        options: serve::Options,
    ) -> Self
    where
        A: super::policy::Authenticator,
        Z: super::policy::Authorizer,
        T: super::policy::TenantResolver,
    {
        let relay = independent_relay_key();
        let pin = identity::mesh_id(relay.cert[0].as_ref());
        assert_ne!(pin, identity::mesh_id(mesh.device.spki()));
        assert_ne!(pin, identity::mesh_id(mesh.authority.root_spki()));
        let db = temp.0.join("relay.sqlite3");
        let clock = Clock::manual_for_test();
        clock.resume_at(NOW);
        let store = SqliteStore::open(&db, clock.clone(), store_policy(&options))
            .await
            .unwrap();
        store.skip_fsync_for_test().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel();
        let (obs, events) = mpsc::channel(64);
        let (accept_faults, injected) = mpsc::unbounded_channel();
        let faults = Arc::new(Faults::default());
        let connect_grant_gate = Arc::new(Gate::default());
        let request_gate = Arc::new(Gate::default());
        let shutdown_gate = Arc::new(Gate::default());
        let write_gate = Arc::new(Gate::default());
        let lists = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let lose_pushes = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let task = tokio::spawn(serve::run(
            listener,
            relay,
            (super::admission::Roots::new(roots).unwrap(), policy),
            store,
            clock.clone(),
            (
                Observer {
                    events: Some(obs),
                    faults: faults.clone(),
                    connect_grant_gate: connect_grant_gate.clone(),
                    request_gate: request_gate.clone(),
                    shutdown_gate: shutdown_gate.clone(),
                    write_gate: write_gate.clone(),
                    lists: lists.clone(),
                    lose_pushes: lose_pushes.clone(),
                    accept_faults: Some(tokio::sync::Mutex::new(injected)),
                },
                options,
            ),
            stopped,
        ));
        Self {
            stop,
            task,
            events,
            accept_faults,
            faults,
            connect_grant_gate,
            request_gate,
            shutdown_gate,
            write_gate,
            lists,
            lose_pushes,
            db,
            clock,
            addr,
            pin,
            mesh,
            temp,
        }
    }

    pub(crate) async fn start_listing_at_most(rows: usize) -> Self {
        let (temp, mesh) = Self::mesh();
        let root = mesh.authority.root_spki().to_vec();
        let mut tenants = super::policy::EnrolledTenants::default();
        tenants.enroll(&root, identity::fingerprint(&root)).unwrap();
        Self::start_with_options(
            temp,
            mesh,
            vec![root],
            super::policy::RelayPolicy::new(
                super::policy::MemberAuthenticator,
                super::policy::InNetwork,
                tenants,
            ),
            serve::Options {
                list_rows: Some(rows),
                ..Default::default()
            },
        )
        .await
    }

    pub(crate) async fn start_proxy() -> Self {
        let (temp, mesh) = Self::mesh();
        let root = mesh.authority.root_spki().to_vec();
        let mut tenants = super::policy::EnrolledTenants::default();
        tenants.enroll(&root, identity::fingerprint(&root)).unwrap();
        Self::start_proxy_with(
            temp,
            mesh,
            vec![root],
            super::policy::RelayPolicy::new(
                super::policy::MemberAuthenticator,
                super::policy::InNetwork,
                tenants,
            ),
            serve::Options {
                plaintext_endpoints: true,
                ..Default::default()
            },
        )
        .await
    }

    pub(super) async fn start_proxy_with<A, Z, T>(
        temp: TempDir,
        mesh: InitializedMesh,
        roots: Vec<Vec<u8>>,
        policy: super::policy::RelayPolicy<A, Z, T>,
        options: serve::Options,
    ) -> Self
    where
        A: super::policy::Authenticator,
        Z: super::policy::Authorizer,
        T: super::policy::TenantResolver,
    {
        let identity = independent_relay_identity();
        let pin = identity::mesh_id(identity.spki());
        assert_ne!(pin, identity::mesh_id(mesh.device.spki()));
        assert_ne!(pin, identity::mesh_id(mesh.authority.root_spki()));
        let db = temp.0.join("relay.sqlite3");
        let clock = Clock::manual_for_test();
        clock.resume_at(NOW);
        let store = SqliteStore::open(&db, clock.clone(), store_policy(&options))
            .await
            .unwrap();
        store.skip_fsync_for_test().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel();
        let (obs, events) = mpsc::channel(64);
        let (accept_faults, injected) = mpsc::unbounded_channel();
        let faults = Arc::new(Faults::default());
        let connect_grant_gate = Arc::new(Gate::default());
        let request_gate = Arc::new(Gate::default());
        let shutdown_gate = Arc::new(Gate::default());
        let write_gate = Arc::new(Gate::default());
        let lists = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let lose_pushes = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let task = tokio::spawn(serve::run_proxy(
            listener,
            identity,
            (super::admission::Roots::new(roots).unwrap(), policy),
            store,
            clock.clone(),
            (
                Observer {
                    events: Some(obs),
                    faults: faults.clone(),
                    connect_grant_gate: connect_grant_gate.clone(),
                    request_gate: request_gate.clone(),
                    shutdown_gate: shutdown_gate.clone(),
                    write_gate: write_gate.clone(),
                    lists: lists.clone(),
                    lose_pushes: lose_pushes.clone(),
                    accept_faults: Some(tokio::sync::Mutex::new(injected)),
                },
                options,
            ),
            stopped,
        ));
        Self {
            stop,
            task,
            events,
            accept_faults,
            faults,
            connect_grant_gate,
            request_gate,
            shutdown_gate,
            write_gate,
            lists,
            lose_pushes,
            db,
            clock,
            addr,
            pin,
            mesh,
            temp,
        }
    }

    fn root(&self) -> String {
        identity::fingerprint(self.mesh.authority.root_spki())
    }

    fn device(&self) -> String {
        identity::fingerprint(self.mesh.device.spki())
    }

    async fn dial(
        &self,
        device: &DeviceIdentity,
        pin: [u8; 32],
    ) -> Result<MeshStream, HandshakeError> {
        let tcp = TcpStream::connect(self.addr).await.unwrap();
        dial_relay_socket(tcp, device, pin, Instant::now() + TEST_LIMIT).await
    }

    async fn admit(&self) -> MeshStream {
        let mut ws = self
            .dial(&self.mesh.device, self.pin)
            .await
            .expect("pinned TLS/WS admission failed");
        ws.send(text(hello(&self.root(), self.mesh.credential.as_bytes())))
            .await
            .unwrap();
        assert_eq!(
            reply(&mut ws).await,
            json!({
                "type":"relay_ready", "v":1, "root":self.root(), "device":self.device(),
            })
        );
        ws
    }

    fn lease_rows(&self) -> i64 {
        rusqlite::Connection::open(&self.db)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM devices", [], |row| row.get(0))
            .unwrap()
    }

    fn generation_and_online(&self) -> (i64, i64) {
        rusqlite::Connection::open(&self.db).unwrap().query_row(
            "SELECT active_generation, online FROM devices WHERE tenant_id = ?1 AND device_id = ?2",
            [&self.root(), &self.device()], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap()
    }

    async fn stop_result(mut self) -> std::io::Result<Vec<Phase>> {
        self.stop.send(()).unwrap();
        let result = self.task.await.unwrap();
        let mut remaining = Vec::new();
        while let Some(phase) = self.events.recv().await {
            remaining.push(phase);
        }
        result.map(|()| remaining)
    }

    pub(crate) async fn stop(self) -> Vec<Phase> {
        self.stop_result().await.unwrap()
    }
}

fn hello(root: &str, member: &[u8]) -> Value {
    json!({"type":"relay_hello", "v":1, "root":root, "member":base64_encode(member)})
}

fn text(value: Value) -> Message {
    Message::Text(value.to_string().into())
}

async fn reply(ws: &mut MeshStream) -> Value {
    let frame = ws.next().await;
    let Some(Ok(Message::Text(reply))) = frame else {
        panic!("expected relay text reply, got {frame:?}");
    };
    serde_json::from_str(&reply).unwrap()
}

async fn generic_close(ws: &mut MeshStream, code: u16, reason: &str) {
    let frame = ws.next().await;
    let Some(Ok(Message::Close(Some(close)))) = frame else {
        panic!("expected generic relay close, got {frame:?}");
    };
    assert_eq!(u16::from(close.code), code);
    assert_eq!(close.reason, reason);
    assert!(ws.next().await.is_none_or(|result| result.is_err()));
}

fn transport_write_closed(error: &tokio_tungstenite::tungstenite::Error) -> bool {
    matches!(error, tokio_tungstenite::tungstenite::Error::Io(_))
}

#[test]
fn oversized_frame_write_accepts_only_transport_errors() {
    use tokio_tungstenite::tungstenite::{
        error::{CapacityError, ProtocolError},
        Error,
    };

    for kind in [
        std::io::ErrorKind::BrokenPipe,
        std::io::ErrorKind::ConnectionReset,
        std::io::ErrorKind::ConnectionAborted,
        std::io::ErrorKind::NotConnected,
    ] {
        assert!(transport_write_closed(&Error::Io(std::io::Error::from(
            kind
        ))));
    }
    assert!(!transport_write_closed(&Error::Capacity(
        CapacityError::MessageTooLong {
            size: 2,
            max_size: 1
        },
    )));
    assert!(!transport_write_closed(&Error::Protocol(
        ProtocolError::SendAfterClosing,
    )));
}

#[cfg(target_os = "linux")]
#[test]
fn linux_retryable_accept_errno_includes_eperm() {
    assert!(serve::retryable_linux_accept_errno(Some(libc::EPERM)));
}

#[tokio::test]
async fn relay_listener_retries_accept_errors_without_stopping_peers() {
    timeout(TEST_LIMIT, async {
        use std::io::ErrorKind::*;
        let mut f = Fixture::start().await;
        let mut peer = f.admit().await;
        for kind in [Interrupted, ConnectionAborted, OutOfMemory] {
            f.accept_faults.send(kind).unwrap();
            while f
                .events
                .recv()
                .await
                .expect("listener stopped on transient accept error")
                != Phase::AcceptRetry
            {}
        }
        peer.send(text(json!({"type":"list","v":1,"id":"alive"})))
            .await
            .unwrap();
        assert_eq!(reply(&mut peer).await["id"], "alive");
        let _fresh = f.admit().await;
        // A stop during accept backoff must not wait for any external socket.
        f.accept_faults.send(Interrupted).unwrap();
        while f.events.recv().await.unwrap() != Phase::AcceptRetry {}
        f.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn relay_shutdown_gives_sqlite_drain_a_fresh_deadline_after_abort() {
    let fixture = Fixture::start().await;
    let (grant_waiting, _hold_grant) = fixture.connect_grant_gate.arm();
    let (canceled_waiting, release_worker) = fixture.faults.connect_canceled.arm();
    let mut socket = fixture
        .dial(&fixture.mesh.device, fixture.pin)
        .await
        .unwrap();
    socket
        .send(text(hello(
            &fixture.root(),
            fixture.mesh.credential.as_bytes(),
        )))
        .await
        .unwrap();
    grant_waiting.await.unwrap();

    tokio::time::pause();
    let (shutdown_waiting, start_shutdown) = fixture.shutdown_gate.arm();
    let shutdown = tokio::spawn(fixture.stop_result());
    shutdown_waiting.await.unwrap();
    start_shutdown.send(true).unwrap();
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(2_001)).await;
    canceled_waiting.await.unwrap();
    release_worker.send(()).unwrap();

    shutdown
        .await
        .unwrap()
        .expect("relay SQLite worker did not receive a fresh drain deadline");
}

#[tokio::test]
async fn relay_listener_isolates_a_panicking_connection_task() {
    use crate::relay::policy::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    struct PanicOnce(Arc<AtomicBool>);
    impl Authenticator for PanicOnce {
        fn authenticate(
            &self,
            verified: &VerifiedAdmission,
            tenant: &str,
        ) -> Result<Option<Principal>, PolicyError> {
            assert!(
                !self.0.swap(false, Ordering::Relaxed),
                "injected task panic"
            );
            MemberAuthenticator.authenticate(verified, tenant)
        }
    }

    timeout(TEST_LIMIT, async {
        let (temp, mesh) = Fixture::mesh();
        let root = mesh.authority.root_spki().to_vec();
        let mut tenants = EnrolledTenants::default();
        tenants.enroll(&root, identity::fingerprint(&root)).unwrap();
        let gate = Arc::new(AtomicBool::new(false));
        let f = Fixture::start_with(
            temp,
            mesh,
            vec![root],
            RelayPolicy::new(PanicOnce(gate.clone()), InNetwork, tenants),
        )
        .await;
        let mut peer = f.admit().await;
        // A task-level I/O failure (EOF during TLS) must also be isolated.
        drop(TcpStream::connect(f.addr).await.unwrap());
        gate.store(true, Ordering::Relaxed);
        let mut bad = f.dial(&f.mesh.device, f.pin).await.unwrap();
        bad.send(text(hello(&f.root(), f.mesh.credential.as_bytes())))
            .await
            .unwrap();
        assert!(bad.next().await.is_none_or(|frame| frame.is_err()));
        peer.send(text(json!({"type":"list","v":1,"id":"alive"})))
            .await
            .unwrap();
        assert_eq!(reply(&mut peer).await["id"], "alive");
        let _fresh = f.admit().await;
        f.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn relay_refuses_unbound_or_out_of_interval_members_before_store() {
    timeout(TEST_LIMIT, async {
        let mut fixture = Fixture::start().await;
        let root = fixture.root();
        let foreign =
            RootAuthority::init(&fixture.temp.0.join("foreign"), "foreign", NOW, VALIDITY).unwrap();
        let invite = fixture
            .mesh
            .authority
            .create_invite(NOW, VALIDITY, vec![])
            .unwrap();
        let first = join_local(
            &fixture.temp.0.join("first"),
            invite.expose_secret(),
            "delegated",
            NOW,
        )
        .unwrap();
        let spki = fixture.mesh.device.spki();
        let expired = fixture
            .mesh
            .authority
            .issue_for(spki, NOW - VALIDITY, VALIDITY)
            .unwrap();
        let future = fixture
            .mesh
            .authority
            .issue_for(spki, NOW + 1, VALIDITY)
            .unwrap();
        // Both are within the mesh skew, so it is the relay gate that must refuse.
        for member in [&expired, &future] {
            identity::verify(
                fixture.mesh.authority.root_spki(),
                Some(member.as_bytes()),
                spki,
                NOW,
            )
            .unwrap();
        }
        for (device, presentation) in [
            (
                &foreign.device,
                hello(
                    &identity::fingerprint(foreign.authority.root_spki()),
                    foreign.credential.as_bytes(),
                ),
            ),
            (&foreign.device, hello(&root, foreign.credential.as_bytes())),
            (
                &foreign.device,
                hello(&root, fixture.mesh.credential.as_bytes()),
            ),
            (&first.device, hello(&root, first.credential.as_bytes())),
            (&fixture.mesh.device, hello(&root, expired.as_bytes())),
            (&fixture.mesh.device, hello(&root, future.as_bytes())),
            (
                &fixture.mesh.device,
                json!({"type":"relay_hello","v":1,"root":root,"member":"%%secret-path%%"}),
            ),
            (
                &fixture.mesh.device,
                json!({"type":"relay_hello","v":1,"root":root}),
            ),
        ] {
            let mut socket = fixture.dial(device, fixture.pin).await.unwrap();
            socket.send(text(presentation)).await.unwrap();
            generic_close(&mut socket, 1008, "unauthenticated").await;
            assert_eq!(fixture.lease_rows(), 0);
        }
        assert_eq!(
            fixture.stop().await,
            [Phase::TlsProof, Phase::ConnectionEnded].repeat(8),
            "a refused presentation advanced past TLS proof"
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn relay_wrong_pin_stops_before_client_proof_or_store() {
    timeout(TEST_LIMIT, async {
        let mut fixture = Fixture::start().await;
        let mut wrong_pin = fixture.pin;
        wrong_pin[31] ^= 1;
        assert_eq!(
            fixture.dial(&fixture.mesh.device, wrong_pin).await.err(),
            Some(HandshakeError::UnexpectedPeer)
        );
        assert_eq!(fixture.lease_rows(), 0);
        assert_eq!(
            fixture.events.recv().await,
            Some(Phase::ConnectionEnded),
            "TLS client proof completed despite a wrong server pin"
        );
        assert!(fixture.stop().await.is_empty());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn relay_tls_pin_and_membership_gate_before_application() {
    timeout(TEST_LIMIT, async {
        let mut fixture = Fixture::start().await;
        let _ws = fixture.admit().await;
        let database = rusqlite::Connection::open(&fixture.db).unwrap();
        let online: i64 = database
            .query_row(
                "SELECT online FROM devices WHERE tenant_id = ?1 AND device_id = ?2",
                [&fixture.root(), &fixture.device()],
                |row| row.get(0),
            )
            .expect("winning lease must already be committed when relay_ready arrives");
        assert_eq!(online, 1);
        for phase in [
            Phase::TlsProof,
            Phase::MemberVerified,
            Phase::ConnectWaiting,
            Phase::ConnectCommitted,
            Phase::ReadyQueued,
            Phase::ReadyWritten,
        ] {
            assert_eq!(fixture.events.recv().await, Some(phase));
        }
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn relay_rejects_operations_before_ready_including_pipelined_frames() {
    timeout(TEST_LIMIT, async {
        let fixture = Fixture::start().await;
        for op in ["list", "send", "receipt"] {
            let request = text(json!({"type":op, "id":"pre-ready"}));
            let mut socket = fixture
                .dial(&fixture.mesh.device, fixture.pin)
                .await
                .unwrap();
            socket.send(request.clone()).await.unwrap();
            generic_close(&mut socket, 1008, "unauthenticated").await;
            let mut socket = fixture
                .dial(&fixture.mesh.device, fixture.pin)
                .await
                .unwrap();
            socket
                .feed(text(hello(
                    &fixture.root(),
                    fixture.mesh.credential.as_bytes(),
                )))
                .await
                .unwrap();
            socket.feed(request).await.unwrap();
            socket.flush().await.unwrap();
            generic_close(&mut socket, 1002, "protocol error").await;
            assert_eq!(fixture.lease_rows(), 0);
        }
        assert_eq!(
            fixture.stop().await,
            [Phase::TlsProof, Phase::ConnectionEnded].repeat(6)
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn relay_slow_store_blocks_only_that_principal_and_shutdown_is_bounded() {
    timeout(TEST_LIMIT, async {
        let mut fixture = Fixture::start().await;
        let invite = fixture
            .mesh
            .authority
            .create_invite(NOW, VALIDITY, vec![])
            .unwrap();
        let joined = join_local(
            &fixture.temp.0.join("other"),
            invite.expose_secret(),
            "other",
            NOW,
        )
        .unwrap();
        let member = fixture
            .mesh
            .authority
            .admit_first(
                joined.credential.as_bytes(),
                joined.device.spki(),
                NOW,
                VALIDITY,
            )
            .unwrap();
        let (waiting, release) = fixture.faults.connect.arm();
        let mut delayed = fixture
            .dial(&fixture.mesh.device, fixture.pin)
            .await
            .unwrap();
        delayed
            .send(text(hello(
                &fixture.root(),
                fixture.mesh.credential.as_bytes(),
            )))
            .await
            .unwrap();
        waiting.await.unwrap();
        assert!(
            timeout(Duration::from_millis(30), delayed.next())
                .await
                .is_err(),
            "relay_ready must not be sent while Store connect is held"
        );
        assert_eq!(fixture.lease_rows(), 0);
        while let Ok(event) = fixture.events.try_recv() {
            assert!(!matches!(
                event,
                Phase::ConnectCommitted | Phase::ReadyQueued | Phase::ReadyWritten
            ));
        }
        let mut unrelated = fixture.dial(&joined.device, fixture.pin).await.unwrap();
        unrelated
            .send(text(hello(&fixture.root(), member.as_bytes())))
            .await
            .unwrap();
        assert_eq!(
            timeout(Duration::from_secs(1), reply(&mut unrelated))
                .await
                .expect("slow principal blocked unrelated Store admission")["type"],
            "relay_ready"
        );
        release.send(true).unwrap();
        assert_eq!(reply(&mut delayed).await["type"], "relay_ready");
        assert_eq!(fixture.generation_and_online(), (1, 1));

        let (waiting, _never_release) = fixture.faults.connect.arm();
        let mut wedged = fixture
            .dial(&fixture.mesh.device, fixture.pin)
            .await
            .unwrap();
        wedged
            .send(text(hello(
                &fixture.root(),
                fixture.mesh.credential.as_bytes(),
            )))
            .await
            .unwrap();
        waiting.await.unwrap();
        timeout(Duration::from_secs(3), fixture.stop())
            .await
            .expect("shutdown waited indefinitely on Store");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn relay_delayed_pre_ready_request_preserves_incumbent() {
    timeout(TEST_LIMIT, async {
        let mut fixture = Fixture::start().await;
        let mut incumbent = fixture.admit().await;
        assert_eq!(fixture.generation_and_online(), (1, 1));
        // Hold a real SQLite write lock. The replacement's complete hello is
        // accepted on the wire; the forbidden request is a separate write.
        let mut database = rusqlite::Connection::open(&fixture.db).unwrap();
        let transaction = database
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        let mut replacement = fixture
            .dial(&fixture.mesh.device, fixture.pin)
            .await
            .unwrap();
        replacement
            .send(text(hello(
                &fixture.root(),
                fixture.mesh.credential.as_bytes(),
            )))
            .await
            .unwrap();
        while fixture.events.recv().await != Some(Phase::ConnectWaiting) {}
        while fixture.events.recv().await != Some(Phase::ConnectWaiting) {}
        replacement
            .send(text(json!({"type":"list","v":1,"id":"before-commit"})))
            .await
            .unwrap();
        generic_close(&mut replacement, 1002, "protocol error").await;
        transaction.rollback().unwrap();
        incumbent
            .send(text(json!({"type":"list","v":1,"id":"incumbent"})))
            .await
            .unwrap();
        assert_eq!(reply(&mut incumbent).await["id"], "incumbent");
        assert_eq!(fixture.generation_and_online(), (1, 1));
        assert!(!fixture.stop().await.contains(&Phase::ConnectCommitted));
    })
    .await
    .expect("pre-ready read must win while SQLite is busy");
}

#[tokio::test]
async fn relay_early_input_releases_store_before_its_close_write() {
    timeout(TEST_LIMIT, async {
        let mut fixture = Fixture::start().await;
        let root = fixture.root();
        let (stalling, stalling_member) = delivery_wire::add_member(&mut fixture, "stalling");
        let (bystander, bystander_member) = delivery_wire::add_member(&mut fixture, "bystander");

        // The first connect keeps the Store's one worker until its grant, so
        // the other two wait for it in the order they arrive.
        let (granted, grant) = fixture.connect_grant_gate.arm();
        let mut first = fixture
            .dial(&fixture.mesh.device, fixture.pin)
            .await
            .unwrap();
        first
            .send(text(hello(&root, fixture.mesh.credential.as_bytes())))
            .await
            .unwrap();
        granted.await.unwrap();
        while fixture.events.recv().await != Some(Phase::ConnectWaiting) {}
        let mut early = fixture.dial(&stalling.device, fixture.pin).await.unwrap();
        early
            .send(text(hello(&root, stalling_member.as_bytes())))
            .await
            .unwrap();
        while fixture.events.recv().await != Some(Phase::ConnectWaiting) {}
        let mut other = fixture.dial(&bystander.device, fixture.pin).await.unwrap();
        other
            .send(text(hello(&root, bystander_member.as_bytes())))
            .await
            .unwrap();
        while fixture.events.recv().await != Some(Phase::ConnectWaiting) {}

        // The peer speaks before its grant and then does not take the close.
        let (closing, close) = fixture.write_gate.arm();
        early
            .send(text(json!({"type":"list","v":1,"id":"before-grant"})))
            .await
            .unwrap();
        closing.await.unwrap();

        // Nothing here waits on a socket, and Store work holds paused time
        // still: the second passes only once the relay has nothing left to do.
        tokio::time::pause();
        grant.send(true).unwrap();
        timeout(Duration::from_secs(1), async {
            for _ in 0..2 {
                while fixture.events.recv().await != Some(Phase::ConnectCommitted) {}
            }
        })
        .await
        .expect("a peer that does not take its close frame kept the Store from another device");
        tokio::time::resume();

        assert_eq!(reply(&mut first).await["type"], "relay_ready");
        assert_eq!(reply(&mut other).await["type"], "relay_ready");
        close.send(true).unwrap();
        generic_close(&mut early, 1002, "protocol error").await;
        assert_eq!(fixture.lease_rows(), 2, "the refused peer left a lease");
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn relay_early_input_releases_a_running_store_connect_before_its_close_write() {
    timeout(TEST_LIMIT, async {
        let mut fixture = Fixture::start().await;
        let root = fixture.root();
        let (bystander, bystander_member) = delivery_wire::add_member(&mut fixture, "bystander");

        // A foreign write lock keeps the early peer's Store job retrying, so
        // that job is running, not queued, when the peer speaks. It retries
        // for 127 ms and the peer has to be at its held close before that:
        // without Nagle its frame needs under a millisecond, not 40 ms.
        let mut database = rusqlite::Connection::open(&fixture.db).unwrap();
        let locked = database
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        let (closing, close) = fixture.write_gate.arm();
        let tcp = TcpStream::connect(fixture.addr).await.unwrap();
        tcp.set_nodelay(true).unwrap();
        let mut early = dial_relay_socket(
            tcp,
            &fixture.mesh.device,
            fixture.pin,
            Instant::now() + TEST_LIMIT,
        )
        .await
        .unwrap();
        early
            .send(text(hello(&root, fixture.mesh.credential.as_bytes())))
            .await
            .unwrap();
        while fixture.events.recv().await != Some(Phase::ConnectWaiting) {}
        early
            .send(text(json!({"type":"list","v":1,"id":"before-grant"})))
            .await
            .unwrap();
        closing.await.unwrap();
        locked.rollback().unwrap();

        // The job finds its grant gone. It must not go on holding the
        // database for a peer whose close frame is still unwritten.
        let mut other = fixture.dial(&bystander.device, fixture.pin).await.unwrap();
        other
            .send(text(hello(&root, bystander_member.as_bytes())))
            .await
            .unwrap();
        let ready = timeout(Duration::from_secs(3), reply(&mut other))
            .await
            .expect("the Store job of a peer that does not take its close frame kept the database");
        assert_eq!(ready["type"], "relay_ready");
        close.send(true).unwrap();
        generic_close(&mut early, 1002, "protocol error").await;
        assert_eq!(fixture.lease_rows(), 1, "the refused peer left a lease");
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn relay_early_input_returns_its_place_before_its_close_write() {
    timeout(TEST_LIMIT, async {
        let (temp, mesh) = Fixture::mesh();
        let trusted = mesh.authority.root_spki().to_vec();
        let mut tenants = super::policy::EnrolledTenants::default();
        tenants
            .enroll(&trusted, identity::fingerprint(&trusted))
            .unwrap();
        let mut fixture = Fixture::start_with_options(
            temp,
            mesh,
            vec![trusted],
            super::policy::RelayPolicy::new(
                super::policy::MemberAuthenticator,
                super::policy::InNetwork,
                tenants,
            ),
            serve::Options {
                limits: serve::Limits {
                    admitted: 1,
                    ..Default::default()
                },
                plaintext_endpoints: true,
                ..Default::default()
            },
        )
        .await;
        let root = fixture.root();
        let (bystander, bystander_member) = delivery_wire::add_member(&mut fixture, "bystander");

        // The early peer takes the relay's one place for a device. It speaks
        // while its Store connect is held and then does not take the close.
        let (connecting, _connect) = fixture.faults.connect.arm();
        let mut early = fixture
            .dial(&fixture.mesh.device, fixture.pin)
            .await
            .unwrap();
        early
            .send(text(hello(&root, fixture.mesh.credential.as_bytes())))
            .await
            .unwrap();
        connecting.await.unwrap();
        let (closing, close) = fixture.write_gate.arm();
        early
            .send(text(json!({"type":"list","v":1,"id":"before-grant"})))
            .await
            .unwrap();
        closing.await.unwrap();

        // It will not be admitted any more, so another device gets the place.
        let mut other = fixture.dial(&bystander.device, fixture.pin).await.unwrap();
        other
            .send(text(hello(&root, bystander_member.as_bytes())))
            .await
            .unwrap();
        let admitted = other.next().await;
        assert!(
            matches!(&admitted, Some(Ok(Message::Text(ready))) if ready.contains("relay_ready")),
            "a peer that does not take its close frame kept the relay's one place: {admitted:?}"
        );
        close.send(true).unwrap();
        generic_close(&mut early, 1002, "protocol error").await;
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn relay_disconnect_fences_store_lease_when_replacement_holds_principal_slot() {
    timeout(TEST_LIMIT, async {
        let mut fixture = Fixture::start().await;
        let mut incumbent = fixture.admit().await;
        assert_eq!(fixture.generation_and_online(), (1, 1));

        let (waiting, reject) = fixture.faults.connect.arm();
        let mut replacement = fixture
            .dial(&fixture.mesh.device, fixture.pin)
            .await
            .unwrap();
        replacement
            .send(text(hello(
                &fixture.root(),
                fixture.mesh.credential.as_bytes(),
            )))
            .await
            .unwrap();
        waiting.await.unwrap();

        incumbent.close(None).await.unwrap();
        drop(incumbent);
        tokio::time::sleep(Duration::from_millis(2_100)).await;
        reject.send(false).unwrap();
        assert!(replacement
            .next()
            .await
            .is_none_or(|frame| frame.is_err() || matches!(frame, Ok(Message::Close(_)))));

        // Both connections end, the incumbent's after its cleanup. The durable
        // part of that has no limit of its own, only the one of this test.
        for _ in 0..2 {
            while fixture.events.recv().await != Some(Phase::ConnectionEnded) {}
        }
        assert_eq!(
            fixture.generation_and_online().1,
            0,
            "incumbent lease remained online after replacement failed"
        );
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn relay_failed_ready_flush_retires_stale_incumbent_without_publishing() {
    timeout(TEST_LIMIT, async {
        let mut fixture = Fixture::start().await;
        let mut incumbent = fixture.admit().await;
        while fixture.events.recv().await != Some(Phase::ReadyWritten) {}
        while fixture.events.try_recv().is_ok() {}
        let (writing, fail) = fixture.faults.ready_write.arm();
        let mut replacement = fixture.dial(&fixture.mesh.device, fixture.pin).await.unwrap();
        replacement.send(text(hello(&fixture.root(), fixture.mesh.credential.as_bytes()))).await.unwrap();
        writing.await.unwrap();
        assert_eq!(fixture.generation_and_online(), (2, 1), "replacement commit precedes ready flush");
        assert!(timeout(Duration::from_millis(30), incumbent.next()).await.is_err(), "incumbent retired before ready flushed or failed");
        while let Ok(event) = fixture.events.try_recv() {
            assert_ne!(event, Phase::ActorPublished);
        }
        fail.send(false).unwrap();
        assert!(replacement.next().await.is_none_or(|frame| frame.is_err()));
        assert!(incumbent.next().await.is_none_or(|frame| frame.is_err()));
        for _ in 0..2 {
            loop {
                let event = fixture.events.recv().await.unwrap();
                assert_ne!(event, Phase::ActorPublished);
                if event == Phase::ConnectionEnded { break; }
            }
        }
        assert_eq!(fixture.generation_and_online(), (2, 0));
        let db = rusqlite::Connection::open(&fixture.db).unwrap();
        let active: i64 = db.query_row("SELECT COUNT(*) FROM devices WHERE online != 0 OR active_nonce IS NOT NULL OR active_connection_id IS NOT NULL", [], |row| row.get(0)).unwrap();
        assert_eq!(active, 0, "failed ready left a live Store lease");
        let _fresh = fixture.admit().await;
        assert_eq!(fixture.generation_and_online(), (3, 1));
        fixture.stop().await;
    }).await.unwrap();
}

#[tokio::test]
async fn relay_replacement_retires_loser_and_shutdown_joins_actors() {
    timeout(TEST_LIMIT, async {
        let mut fixture = Fixture::start().await;
        let mut loser = fixture.admit().await;
        let renewed = fixture
            .mesh
            .authority
            .issue_for(fixture.mesh.device.spki(), NOW, 2 * VALIDITY)
            .unwrap();
        let mut winner = fixture
            .dial(&fixture.mesh.device, fixture.pin)
            .await
            .expect("winning replacement did not upgrade while old lease was live");
        winner
            .send(text(hello(&fixture.root(), renewed.as_bytes())))
            .await
            .unwrap();
        assert_eq!(reply(&mut winner).await["type"], "relay_ready");
        assert!(loser
            .next()
            .await
            .is_none_or(|frame| frame.is_err() || matches!(frame, Ok(Message::Close(_)))));
        let db = rusqlite::Connection::open(&fixture.db).unwrap();
        assert_eq!(
            db.query_row("SELECT active_generation, online FROM devices", [], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
            })
            .unwrap(),
            (2, 1)
        );
        fixture.clock.manual().unwrap().advance(VALIDITY);
        winner
            .send(text(json!({"type":"list","v":1,"id":"winner"})))
            .await
            .unwrap();
        assert_eq!(reply(&mut winner).await["id"], "winner");
        fixture.clock.manual().unwrap().advance(VALIDITY);
        assert!(winner
            .next()
            .await
            .is_none_or(|frame| frame.is_err() || matches!(frame, Ok(Message::Close(_)))));
        // An upgraded socket that never sends its hello must be joined too.
        let mut stalled = fixture
            .dial(&fixture.mesh.device, fixture.pin)
            .await
            .unwrap();
        timeout(Duration::from_secs(3), fixture.stop())
            .await
            .expect("shutdown waited indefinitely on pre-hello socket");
        assert!(stalled.next().await.is_none_or(|frame| frame.is_err()));
        assert_eq!(
            db.query_row("SELECT online FROM devices", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            0
        );
    })
    .await
    .expect("replacement or shutdown did not complete");
}

#[tokio::test]
async fn relay_replacement_preempts_an_incumbent_stalled_in_reply_write() {
    timeout(TEST_LIMIT, async {
        let fixture = Fixture::start().await;
        let mut incumbent = fixture.admit().await;
        let (writing, _release) = fixture.write_gate.arm();
        incumbent
            .send(text(json!({"type":"list","v":1,"id":"stalled-reply"})))
            .await
            .unwrap();
        writing.await.unwrap();

        let mut replacement = fixture
            .dial(&fixture.mesh.device, fixture.pin)
            .await
            .unwrap();
        replacement
            .send(text(hello(
                &fixture.root(),
                fixture.mesh.credential.as_bytes(),
            )))
            .await
            .unwrap();
        let ready = timeout(Duration::from_secs(1), reply(&mut replacement))
            .await
            .expect("replacement waited behind the incumbent socket write");
        assert_eq!(ready["type"], "relay_ready");
        assert!(incumbent
            .next()
            .await
            .is_none_or(|frame| frame.is_err() || matches!(frame, Ok(Message::Close(_)))));
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn relay_closes_invalid_frames_at_each_wire_phase() {
    use tokio_tungstenite::tungstenite::protocol::frame::{
        coding::{Data, OpCode},
        Frame, FrameHeader,
    };
    fn compressed_text() -> Message {
        Message::Frame(Frame::from_payload(
            FrameHeader {
                rsv1: true,
                is_final: true,
                opcode: OpCode::Data(Data::Text),
                ..FrameHeader::default()
            },
            r#"{"type":"list","id":"compressed"}"#.into(),
        ))
    }
    fn padded(json: &Value, len: usize) -> Message {
        let mut json = json.to_string();
        json.push_str(&" ".repeat(len - json.len()));
        Message::Text(json.into())
    }
    async fn no_text(ws: &mut MeshStream) {
        let result = ws.next().await;
        assert!(
            result.is_none_or(|frame| frame.is_err() || matches!(frame, Ok(Message::Close(_)))),
            "unexpected text reply"
        );
    }
    timeout(TEST_LIMIT, async {
        let fixture = Fixture::start().await;
        let mut presentation = hello(&fixture.root(), fixture.mesh.credential.as_bytes());
        for frame in [
            padded(&presentation, 16 * 1024 + 1),
            compressed_text(),
            Message::Binary(presentation.to_string().into_bytes().into()),
            Message::Text(
                presentation
                    .to_string()
                    .replacen("\"v\":1", "\"v\":1,\"v\":1", 1)
                    .into(),
            ),
        ] {
            let mut ws = fixture
                .dial(&fixture.mesh.device, fixture.pin)
                .await
                .unwrap();
            ws.send(frame).await.unwrap();
            no_text(&mut ws).await;
            assert_eq!(fixture.lease_rows(), 0);
        }
        presentation["v"] = json!(2);
        let mut ws = fixture
            .dial(&fixture.mesh.device, fixture.pin)
            .await
            .unwrap();
        ws.send(text(presentation.clone())).await.unwrap();
        no_text(&mut ws).await;
        assert_eq!(fixture.lease_rows(), 0);

        presentation["v"] = json!(1);
        let mut ws = fixture
            .dial(&fixture.mesh.device, fixture.pin)
            .await
            .unwrap();
        ws.send(padded(&presentation, 16 * 1024)).await.unwrap();
        assert_eq!(reply(&mut ws).await["type"], "relay_ready");
        let list = json!({"type":"list","v":1,"id":"max"});
        ws.send(padded(&list, 1024 * 1024)).await.unwrap();
        assert_eq!(reply(&mut ws).await["id"], "max");
        // A frame rejected from its header can close while the client is
        // still writing its payload. Either outcome must yield no text reply.
        if let Err(error) = ws.send(padded(&list, 1024 * 1024 + 1)).await {
            assert!(
                transport_write_closed(&error),
                "unexpected local write error: {error}"
            );
        }
        no_text(&mut ws).await;
        for bad in [
            text(json!({"type":"unknown","id":"uncorrelatable"})),
            text(json!({"type":"list","v":2,"id":"wrong-version"})),
            text(json!({"type":"list","id":"missing-version"})),
            text(json!({"type":"list","v":1,"rpc_reply":true,"id":"wrong-direction"})),
            text(json!({"type":"receipt","v":1,"id":"not-in-this-slice"})),
            text(json!({"type":"relay_ready","v":1,"id":"wrong-role"})),
            text(presentation),
            Message::Binary(list.to_string().into_bytes().into()),
            compressed_text(),
        ] {
            let mut ws = fixture.admit().await;
            ws.send(bad).await.unwrap();
            no_text(&mut ws).await;
        }
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn relay_errors_are_correlated_only_for_valid_authenticated_requests() {
    timeout(TEST_LIMIT, async {
        let fixture = Fixture::start().await;
        let mut ws = fixture.admit().await;
        ws.send(text(
            json!({"type":"snapshot", "v":1, "id":"request-A", "member":"!", "manifest":"!"}),
        ))
        .await
        .unwrap();
        assert_eq!(
            reply(&mut ws).await,
            json!({
                "type":"error", "id":"request-A", "rpc_reply":true,
                "code":"invalid_argument", "message":"invalid snapshot request",
            })
        );
        ws.send(Message::Text(
            r#"{"type":"list","v":1,"id":"ambiguous-A","id":"ambiguous-B"}"#.into(),
        ))
        .await
        .unwrap();
        let Some(Ok(Message::Close(Some(close)))) = ws.next().await else {
            panic!("ambiguous frame did not get a generic close");
        };
        assert_eq!(u16::from(close.code), 1002);
        assert_eq!(close.reason, "protocol error");
        assert!(ws.next().await.is_none_or(|result| result.is_err()));
        fixture.stop().await;
    })
    .await
    .unwrap();
}
