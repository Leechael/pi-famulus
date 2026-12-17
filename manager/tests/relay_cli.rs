#![cfg(unix)]

mod common;

use ring::{
    rand::SystemRandom,
    signature::{Ed25519KeyPair, KeyPair},
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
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
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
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
        let mut command = tokio::process::Command::from(common::command(BIN));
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
        ("plaintext_endpoints", json!("true")),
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
async fn relay_config_rejects_insecure_database_permissions() {
    let fixture = Setup::new();
    let db = fixture.dir.join("relay.sqlite");
    let mut config = fixture.config();
    config["plaintext_endpoints"] = json!(true);
    fixture.write(&config);
    fs::set_permissions(&fixture.dir, fs::Permissions::from_mode(0o750)).unwrap();
    let output = fixture.output().await;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("private relay database"));
    assert!(!db.exists());

    fs::set_permissions(&fixture.dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(&db, b"").unwrap();
    fs::set_permissions(&db, fs::Permissions::from_mode(0o640)).unwrap();
    let output = fixture.output().await;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("private relay database"));
    assert_eq!(fs::metadata(db).unwrap().len(), 0);
}

#[tokio::test]
async fn relay_config_rejects_insecure_sidecar_before_creating_database() {
    let fixture = Setup::new();
    fixture.write(&fixture.config());
    let db = fixture.dir.join("relay.sqlite");
    let wal = fixture.dir.join("relay.sqlite-wal");
    fs::write(&wal, b"").unwrap();
    fs::set_permissions(&wal, fs::Permissions::from_mode(0o640)).unwrap();

    let output = fixture.output().await;

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("private relay database"));
    assert!(!db.exists(), "database was created before rejecting its sidecar");
}

#[tokio::test]
async fn relay_serve_starts_real_sqlite_listener_and_joins_on_sigterm() {
    let fixture = Setup::new();
    // Restart against the same DB and TLS pin, this time with an explicit opt-in.
    for opt_in in [false, true] {
        let mut config = fixture.config();
        if opt_in {
            config["plaintext_endpoints"] = json!(true);
        }
        fixture.write(&config);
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
        assert_eq!(
            fs::metadata(&db_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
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

#[tokio::test]
async fn zero_config_relay_init_roots_info_and_serve_work_without_config_file() {
    let fixture = Setup::new();
    let home = fixture.dir.join("home");
    let relay_dir = fixture.dir.join("zero-relay");

    // Create a local mesh root and export its pubkey
    let init_mesh = common::command(BIN)
        .args(["--home"])
        .arg(&home)
        .args(["intercom", "mesh", "create", "--name", "rooty"])
        .output()
        .unwrap();
    assert!(init_mesh.status.success(), "{init_mesh:?}");

    let pubkey_out = common::command(BIN)
        .args(["--home"])
        .arg(&home)
        .args(["intercom", "mesh", "pubkey"])
        .output()
        .unwrap();
    assert!(pubkey_out.status.success(), "{pubkey_out:?}");
    let pubkey = String::from_utf8(pubkey_out.stdout).unwrap().trim().to_string();
    assert!(pubkey.starts_with("pi-mesh-root-pub-v1."), "{pubkey}");

    // relay init + info + root ls
    let init_relay = common::command(BIN)
        .args(["--home"])
        .arg(&home)
        .args(["relay", "init", "--dir"])
        .arg(&relay_dir)
        .args(["--bind", "127.0.0.1:0", "--root", &pubkey])
        .output()
        .unwrap();
    assert!(init_relay.status.success(), "{init_relay:?}");
    let init_text = String::from_utf8(init_relay.stdout).unwrap();
    assert!(init_text.contains("spki_pin:"), "{init_text}");
    assert!(init_text.contains("pi-famulus mesh relay set"), "{init_text}");

    let info_out = common::command(BIN)
        .args(["--home"])
        .arg(&home)
        .args(["relay", "info", "--dir"])
        .arg(&relay_dir)
        .args(["--json"])
        .output()
        .unwrap();
    assert!(info_out.status.success(), "{info_out:?}");
    let info_json: Value = serde_json::from_slice(&info_out.stdout).unwrap();
    assert_eq!(info_json["roots"].as_array().unwrap().len(), 1);

    let roots_ls = common::command(BIN)
        .args(["--home"])
        .arg(&home)
        .args(["relay", "root", "ls", "--dir"])
        .arg(&relay_dir)
        .output()
        .unwrap();
    assert!(roots_ls.status.success(), "{roots_ls:?}");
    assert!(!roots_ls.stdout.is_empty());

    // Zero-config relay serve
    let mut command = tokio::process::Command::from(common::command(BIN));
    command
        .args(["--home"])
        .arg(&home)
        .args(["relay", "serve", "--dir"])
        .arg(&relay_dir)
        .args(["--bind", "127.0.0.1:0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().unwrap();
    let pid = child.id().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
    let line = timeout(DEADLINE, stdout.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let ready: Value = serde_json::from_str(&line).unwrap();
    let addr: SocketAddr = ready["listen"].as_str().unwrap().parse().unwrap();
    assert!(TcpStream::connect(addr).await.is_ok());

    assert_eq!(
        unsafe { libc::kill(pid.try_into().unwrap(), libc::SIGTERM) },
        0
    );
    assert!(timeout(DEADLINE, child.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
}
