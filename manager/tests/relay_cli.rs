#![cfg(unix)]

use ring::{
    rand::SystemRandom,
    signature::{Ed25519KeyPair, KeyPair},
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::time::timeout;

const BIN: &str = env!("CARGO_BIN_EXE_pi-famulus");
const DEADLINE: Duration = Duration::from_secs(5);
const ED25519_SPKI: &[u8] = b"\x30\x2a\x30\x05\x06\x03\x2b\x65\x70\x03\x21\x00";

struct Setup {
    dir: PathBuf,
    pin: String,
}

impl Setup {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("famulus-relay-cli-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let root = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        let relay = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        let public = |private: &[u8]| {
            let key = Ed25519KeyPair::from_pkcs8(private).unwrap();
            [ED25519_SPKI, key.public_key().as_ref()].concat()
        };
        fs::write(dir.join("root.spki"), public(root.as_ref())).unwrap();
        OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(dir.join("relay.key"))
            .unwrap()
            .write_all(relay.as_ref())
            .unwrap();
        let pin = format!("{:x}", Sha256::digest(public(relay.as_ref())));
        Self { dir, pin }
    }

    fn config(&self) -> Value {
        json!({
            "bind": "127.0.0.1:0", "sqlite": "relay.sqlite",
            "tls_key": "relay.key", "roots": [{"root_spki":"root.spki", "tenant":"example"}],
            "limits": {"handshakes": 2, "admitted": 4}
        })
    }

    fn write(&self, config: &Value) {
        fs::write(self.dir.join("relay.json"), config.to_string()).unwrap();
    }

    fn spawn(&self) -> tokio::process::Child {
        let mut command = Command::new(BIN);
        command
            .args(["relay", "serve", "--config"])
            .arg(self.dir.join("relay.json"))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let child = command.spawn().unwrap();
        eprintln!("relay child {}: {command:?}", child.id().unwrap());
        child
    }

    async fn output(&self) -> std::process::Output {
        timeout(DEADLINE, self.spawn().wait_with_output())
            .await
            .unwrap()
            .unwrap()
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn relay_config_refuses_before_opening_database_or_listening() {
    let fixture = Setup::new();
    let invalid = [
        ("tls_key", json!("absent.key")),
        ("bind", json!("http://127.0.0.1:0")),
        ("sqlite", json!("missing-parent/relay.sqlite")),
        ("sqlite", json!(":memory:")),
        ("sqlite", json!(".")),
        ("roots", json!([])),
        (
            "roots",
            json!([{"root_spki":"relay.key", "tenant":"wrong"}]),
        ),
        (
            "roots",
            json!([
                {"root_spki":"root.spki", "tenant":"first"},
                {"root_spki":"root.spki", "tenant":"second"}
            ]),
        ),
        ("limits", json!({"handshakes":0, "admitted":4})),
        ("limits", json!({"handshakes":2, "admitted":129})),
        ("allow_bearer", json!(true)),
    ];
    for (field, value) in invalid {
        let mut cfg = fixture.config();
        cfg[field] = value;
        fixture.write(&cfg);
        let output = fixture.output().await;
        assert!(!output.status.success(), "accepted {cfg}");
        assert!(output.stdout.is_empty(), "became ready: {cfg}");
        assert!(
            !fixture.dir.join("relay.sqlite").exists(),
            "opened SQLite: {cfg}"
        );
    }
}

#[tokio::test]
async fn relay_serve_starts_real_sqlite_listener_and_joins_on_sigterm() {
    let fixture = Setup::new();
    fixture.write(&fixture.config());
    // Restart against the same on-disk DB and TLS pin after graceful shutdown.
    for _ in 0..2 {
        let mut child = fixture.spawn();
        let pid = child.id().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut ready = String::new();
        assert_ne!(
            timeout(DEADLINE, stdout.read_line(&mut ready))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        let ready: Value = serde_json::from_str(&ready).unwrap();
        assert_eq!(
            ready.as_object().unwrap().len(),
            2,
            "readiness must contain only public metadata"
        );
        assert_eq!(ready["spki_pin"], fixture.pin);
        let addr: SocketAddr = ready["listen"].as_str().unwrap().parse().unwrap();

        let db_path = fixture.dir.join("relay.sqlite");
        assert!(db_path.is_file());
        let db = rusqlite::Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let exists: bool = db
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name='endpoint_inbox')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(exists);
        drop(db);

        // Configuration through an alias must not create a second writer.
        let alias = fixture.dir.join("alias.sqlite");
        if !alias.exists() {
            std::os::unix::fs::symlink(&db_path, &alias).unwrap();
        }
        let mut aliased = fixture.config();
        aliased["sqlite"] = json!("alias.sqlite");
        fixture.write(&aliased);
        let other = fixture.output().await;
        assert!(!other.status.success());
        assert!(other.stdout.is_empty());
        fixture.write(&fixture.config());

        let mut plain = TcpStream::connect(addr).await.unwrap();
        plain
            .write_all(b"GET /relay/v1 HTTP/1.1\r\nAuthorization: Bearer invalid\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        let _ = timeout(DEADLINE, plain.read_to_end(&mut response))
            .await
            .unwrap();
        assert!(!response.starts_with(b"HTTP/"));
        // Keep TLS handshake incomplete; shutdown must not wait 15 seconds.
        let _stalled = TcpStream::connect(addr).await.unwrap();
        // This is the child tracked above; it has not been reaped.
        assert_eq!(
            unsafe { libc::kill(pid.try_into().unwrap(), libc::SIGTERM) },
            0
        );
        assert!(timeout(DEADLINE, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
        assert!(TcpStream::connect(addr).await.is_err());
    }
}
