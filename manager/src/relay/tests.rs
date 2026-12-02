use super::serve::{self, Observer, Phase};
use super::store::{Policy, sqlite::SqliteStore};
use crate::clock::Clock;
use crate::intercom::mesh::{
    handshake::{HandshakeError, MeshStream, base64_encode, dial_relay_socket},
    identity::{self, DeviceIdentity, InitializedMesh, RootAuthority},
};
use futures_util::{SinkExt, StreamExt};
use ring::{rand::SystemRandom, signature::Ed25519KeyPair};
use rustls::pki_types::PrivatePkcs8KeyDer;
use rustls::sign::CertifiedKey;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout};
use tokio_tungstenite::tungstenite::Message;

const NOW: u64 = 1_000_000;
const VALIDITY: u64 = 100_000;
const TEST_LIMIT: Duration = Duration::from_secs(5);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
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
    let key = rustls::crypto::ring::default_provider()
        .key_provider
        .load_private_key(PrivatePkcs8KeyDer::from(pkcs8.as_ref().to_vec()).into())
        .unwrap();
    Arc::new(CertifiedKey::new(
        vec![key.public_key().unwrap().as_ref().to_vec().into()],
        key,
    ))
}

struct Fixture {
    stop: oneshot::Sender<()>,
    task: JoinHandle<std::io::Result<()>>,
    events: mpsc::Receiver<Phase>,
    db: PathBuf,
    addr: SocketAddr,
    pin: [u8; 32],
    mesh: InitializedMesh,
    _temp: TempDir,
}

impl Fixture {
    async fn start() -> Self {
        let temp = TempDir::new();
        let mesh = RootAuthority::init(&temp.0.join("mesh"), "device", NOW, VALIDITY).unwrap();
        let relay = independent_relay_key();
        let pin = identity::mesh_id(relay.cert[0].as_ref());
        assert_ne!(pin, identity::mesh_id(mesh.device.spki()));
        assert_ne!(pin, identity::mesh_id(mesh.authority.root_spki()));
        let db = temp.0.join("relay.sqlite3");
        let clock = Clock::manual_for_test();
        clock.resume_at(NOW);
        let store = SqliteStore::open(&db, clock.clone(), Policy::default())
            .await
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel();
        let (obs, events) = mpsc::channel(64);
        let task = tokio::spawn(serve::run(
            listener,
            relay,
            vec![mesh.authority.root_spki().to_vec()],
            store,
            clock,
            Observer(obs),
            stopped,
        ));
        Self {
            stop,
            task,
            events,
            db,
            addr,
            pin,
            mesh,
            _temp: temp,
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

    async fn stop(self) {
        self.stop.send(()).unwrap();
        self.task.await.unwrap().unwrap();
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
async fn relay_errors_are_correlated_only_for_valid_authenticated_requests() {
    timeout(TEST_LIMIT, async {
        let fixture = Fixture::start().await;
        let mut ws = fixture.admit().await;
        for (op, id) in [
            ("list", "request-A"),
            ("send", "request-B"),
            ("receipt", "request-C"),
        ] {
            ws.send(text(json!({"type":op, "id":id}))).await.unwrap();
            assert_eq!(
                reply(&mut ws).await,
                json!({
                    "type":"error", "id":id, "rpc_reply":true,
                    "code":"unavailable", "message":"operation unavailable",
                })
            );
        }
        ws.send(Message::Text(
            r#"{"type":"list","id":"ambiguous-A","id":"ambiguous-B"}"#.into(),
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
