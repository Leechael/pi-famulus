use super::serve::{self, Observer, Phase};
use super::store::{Policy, sqlite::SqliteStore};
use crate::clock::Clock;
use crate::intercom::mesh::identity::{self, RootAuthority};
use futures_util::{SinkExt, StreamExt};
use ring::{rand::SystemRandom, signature::Ed25519KeyPair};
use rustls::pki_types::PrivatePkcs8KeyDer;
use rustls::sign::CertifiedKey;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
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

#[tokio::test]
async fn relay_tls_pin_and_membership_gate_before_application() {
    let temp = TempDir::new();
    let mesh = RootAuthority::init(&temp.0.join("mesh"), "device", NOW, VALIDITY).unwrap();
    let root = identity::fingerprint(mesh.authority.root_spki());
    let device = identity::fingerprint(mesh.device.spki());
    let relay = independent_relay_key();
    let pin = identity::mesh_id(relay.cert[0].as_ref());
    let db = temp.0.join("relay.sqlite3");
    let clock = Clock::manual_for_test();
    clock.resume_at(NOW);
    let store = SqliteStore::open(&db, clock.clone(), Policy::default())
        .await
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel();
    let (obs, mut events) = mpsc::channel(16);
    let task = tokio::spawn(serve::run(
        listener,
        relay,
        vec![mesh.authority.root_spki().to_vec()],
        store,
        clock,
        Observer(obs),
        stopped,
    ));
    let exchange = async {
        let tcp = TcpStream::connect(addr).await.unwrap();
        let mut ws = crate::intercom::mesh::handshake::dial_relay_socket(
            tcp,
            &mesh.device,
            pin,
            Instant::now() + TEST_LIMIT,
        )
        .await?;
        ws.send(Message::Text(json!({
            "type": "relay_hello", "v": 1, "root": root,
            "member": crate::intercom::mesh::handshake::base64_encode(mesh.credential.as_bytes()),
        }).to_string().into())).await.unwrap();
        let Some(Ok(Message::Text(ready))) = ws.next().await else {
            panic!("valid TLS-bound Member did not receive relay_ready");
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&ready).unwrap(),
            json!({
                "type":"relay_ready", "v":1, "root":root, "device":device,
            })
        );
        let database = rusqlite::Connection::open(&db).unwrap();
        let online: i64 = database
            .query_row(
                "SELECT online FROM devices WHERE tenant_id = ?1 AND device_id = ?2",
                [&root, &device],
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
            assert_eq!(events.recv().await, Some(phase));
        }
        stop.send(()).unwrap();
        task.await.unwrap().unwrap();
        Ok::<_, crate::intercom::mesh::handshake::HandshakeError>(())
    };
    assert_eq!(
        timeout(TEST_LIMIT, exchange).await.unwrap(),
        Ok(()),
        "pinned TLS/WS admission failed"
    );
}
