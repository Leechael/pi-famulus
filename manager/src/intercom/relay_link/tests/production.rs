use super::*;
use crate::intercom::{
    self, cli,
    ingress::{Proven, Reservation, Semantics},
    localrpc, port,
};
use std::os::unix::fs::PermissionsExt;
use tokio::sync::mpsc;

mod endpoint;
mod receipt_order;

const MARKER: &str = "relay-e2ee-plain-marker-cf621-e943";
const LIMIT: Duration = Duration::from_secs(10);

/// A pi session on a bridge, as its extension's manager connection has
/// one: the session's port, and the frames pushed to it.
struct Plugin {
    port: Option<port::Port>,
    pushed: mpsc::UnboundedReceiver<Value>,
}

impl Plugin {
    async fn connect(bridge: &intercom::Running, session: &str) -> Self {
        let (tx, mut pushes) = mpsc::channel::<intercom::Push>(128);
        let (seen, pushed) = mpsc::unbounded_channel();
        // The connection's writer: every frame is written as it comes.
        tokio::spawn(async move {
            while let Some(push) = pushes.recv().await {
                let _ = seen.send(push.value);
                if let Some(written) = push.written {
                    let _ = written.send(Ok(()));
                }
            }
        });
        let origin = port::PortOrigin::Manager {
            session_id: session.strip_prefix("pi/").unwrap_or(session).into(),
            pi_pid: std::process::id(),
            protocol: None,
            tx,
        };
        let mut p = Self {
            port: Some(port::Port::new(bridge.runtime.clone(), origin)),
            pushed,
        };
        let res = p
            .request(json!({"op":"register","session":{"id":session,"caps":["read_receipts"]}}))
            .await;
        assert_eq!(res["ok"], true, "{res}");
        p
    }

    async fn request(&mut self, req: Value) -> Value {
        match self.port.as_mut().unwrap().handle(&req).await {
            Ok(mut v) => {
                if intercom::str_field(&v, "error").is_empty() {
                    v["ok"] = json!(true);
                }
                v
            }
            Err(e) => json!({"error":e}),
        }
    }

    /// The next pushed frame that `matches`. `what` names it in the failure
    /// when none comes, next to the types of the frames that came instead.
    async fn until(&mut self, what: &str, matches: impl Fn(&Value) -> bool) -> Value {
        let mut others = Vec::new();
        let found = tokio::time::timeout(LIMIT, async {
            loop {
                let v = self.pushed.recv().await.expect("plugin port closed");
                if matches(&v) {
                    return v;
                }
                others.push(v["type"].to_string());
            }
        })
        .await;
        found.unwrap_or_else(|_| {
            panic!(
                "the session was not pushed {what} within {LIMIT:?}; pushed meanwhile: [{}]",
                others.join(", ")
            )
        })
    }
}

impl Drop for Plugin {
    /// The connection closes.
    fn drop(&mut self) {
        let mut port = self.port.take().unwrap();
        tokio::spawn(async move {
            port.close().await;
        });
    }
}

fn manager_config(f: &mut Fixture, name: &str, pin: [u8; 32]) -> (Config, String) {
    let (joined, member) = add_member(f, name);
    let state = f.temp.0.join(format!("{name}-state"));
    let mesh = state.join("mesh");
    std::fs::create_dir(&state).unwrap();
    std::fs::rename(f.temp.0.join(name), &mesh).unwrap();
    identity::install_own_member(
        &mesh,
        &joined.root_spki,
        joined.device.spki(),
        member.as_bytes(),
        NOW,
        0,
    )
    .unwrap();
    // Darwin has a short sockaddr_un. Keep the socket name separate from the
    // longer test state path without touching any shared manager socket.
    let sockdir = std::env::temp_dir().join(format!("m2-{}", &rpc_id()[..8]));
    let socket = sockdir.join("s.sock");
    let endpoint = format!("wss://{}/relay/v1", f.addr);
    let key = pin.iter().map(|b| format!("{b:02x}")).collect::<String>();
    std::fs::write(state.join("config.json"), json!({"messaging":{"sock":socket,"stateDir":state,"mesh":{"listen":"","lanDiscovery":false},"relay":{"url":endpoint,"key":key}}}).to_string()).unwrap();
    let cfg = Config::load(&state, &cli::Options::without_overrides()).unwrap();
    (cfg, identity::fingerprint(joined.device.spki()))
}

fn clock() -> Clock {
    let clock = Clock::manual_for_test();
    clock.resume_at(NOW);
    clock
}

async fn relay_status(cfg: &Config, predicate: impl Fn(&Value) -> bool) -> Value {
    tokio::time::timeout(LIMIT, async {
        loop {
            let v = localrpc::call_raw(cfg, json!({"op":"status"}))
                .await
                .unwrap();
            if predicate(&v["report"]["relay"]) {
                return v["report"]["relay"].clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("relay status not observed")
}

fn row(f: &Fixture, sql: &str, id: &str) -> bool {
    Database::open(&f.db)
        .unwrap()
        .query_row(sql, [id], |r| r.get(0))
        .unwrap()
}

#[tokio::test]
async fn idle_relay_does_not_rewrite_persistence() {
    let mut f = Fixture::start().await;
    let pin = f.pin;
    let (cfg, device) = manager_config(&mut f, "idle", pin);
    let clock = clock();
    let bridge = intercom::start(cfg.clone(), clock.clone()).await.unwrap();
    relay_status(&cfg, |s| s["status"] == "connected").await;
    let mesh = cfg.state_dir.join("mesh");
    let sequence = mesh.join("relay-manifest.sequence");
    let previous = std::fs::read(&sequence).unwrap();
    let plugin = Plugin::connect(&bridge, SOURCE).await;
    // A real directory change must still be published.
    wait_row(
        &f,
        "SELECT EXISTS(SELECT 1 FROM sessions WHERE owner_device_id=?1)",
        &device,
    )
    .await;
    let published = std::fs::read(&sequence).unwrap();
    assert_ne!(previous, published);
    let db = Database::open(mesh.join("device-ingress.sqlite3")).unwrap();
    let floor = || {
        db.query_row("SELECT floor FROM meta", [], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    let persisted_floor = floor();
    clock.manual().unwrap().advance(50);
    tokio::time::sleep(Duration::from_millis(3400)).await;
    assert_eq!(
        std::fs::read(&sequence).unwrap(),
        published,
        "idle manifest write"
    );
    assert_eq!(floor(), persisted_floor, "idle ingress write");
    assert!(
        bridge
            .runtime
            .network_status()
            .await
            .relay
            .and_then(|r| r.rtt_ms)
            .is_some(),
        "expected network_status().relay.rtt_ms to be populated"
    );
    drop(plugin);
    bridge.shutdown().await;
    std::fs::remove_dir(cfg.sock.parent().unwrap()).unwrap();
    f.stop().await;
}

#[tokio::test]
async fn slow_ingress_persistence_leaves_local_registration_responsive() {
    let mut f = Fixture::start().await;
    let pin = f.pin;
    let (cfg, _) = manager_config(&mut f, "slow", pin);
    let bridge = intercom::start(cfg.clone(), clock()).await.unwrap();
    relay_status(&cfg, |s| s["status"] == "connected").await;
    let rt = bridge.runtime.clone();
    let (entered, started) = tokio::sync::oneshot::channel();
    let (resume, stalled) = std::sync::mpsc::channel();
    let persistence = tokio::task::spawn_blocking(move || {
        rt.with_ingress(|db| {
            let _ = entered.send(());
            if stalled.recv_timeout(Duration::from_secs(5)).is_ok() {
                db.floor(NOW + 1).unwrap();
            }
        })
        .unwrap();
    });
    started.await.unwrap();
    // Span the periodic endpoint poll, which must also stay off the runtime worker.
    tokio::time::sleep(Duration::from_millis(350)).await;
    let plugin =
        tokio::time::timeout(Duration::from_secs(1), Plugin::connect(&bridge, SOURCE)).await;
    resume.send(()).unwrap();
    persistence.await.unwrap();
    drop(plugin.expect("blocked ingress persistence prevented local registration"));
    bridge.shutdown().await;
    std::fs::remove_dir(cfg.sock.parent().unwrap()).unwrap();
    f.stop().await;
}

#[cfg(feature = "test-clock")]
#[tokio::test]
async fn manual_clock_collects_endpoint_tables_and_reports_only_the_persisted_jump() {
    let mut f = Fixture::start().await;
    let pin = f.pin;
    let (cfg, _) = manager_config(&mut f, "clock", pin);
    let clock = clock();
    let bridge = intercom::start(cfg.clone(), clock.clone()).await.unwrap();
    relay_status(&cfg, |s| s["status"] == "connected").await;
    let db = Database::open(cfg.state_dir.join("mesh/device-ingress.sqlite3")).unwrap();
    db.execute_batch("INSERT INTO endpoint_post VALUES ('root','owner','origin','one',X'00',1000001,NULL);
        INSERT INTO endpoint_submission VALUES ('scope','two','session','binding',1000001,'delivered',1000000);
        INSERT INTO endpoint_ingress VALUES ('three','source',1000001,'delivered',1000000,'pi/target');").unwrap();
    let delta = 2 * crate::intercom::prekey::QUEUE_TTL_MS;
    const JUMP: &str = "ingress_floor_forward_jump_ms";
    // No jump is reported before the clock moves: the one read below is
    // this step's.
    assert!(bridge.runtime.status_report().await.get(JUMP).is_none());
    clock.manual().unwrap().advance(delta);
    bridge
        .runtime
        .collect_ingress_for_test_clock()
        .await
        .unwrap();
    for table in ["endpoint_post", "endpoint_submission", "endpoint_ingress"] {
        let rows: i64 = db
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0, "{table}");
    }
    // A status read leaves the jump out while the ledger is in use, and
    // the bridge's hourly collection uses it when the clock moves. Status
    // is asked until it reports a jump: none, or a wrong one, still fails.
    let asked = std::time::Instant::now();
    let mut status = bridge.runtime.status_report().await;
    while status.get(JUMP).is_none() && asked.elapsed() < LIMIT {
        tokio::time::sleep(Duration::from_millis(5)).await;
        status = bridge.runtime.status_report().await;
    }
    assert_eq!(status[JUMP], delta);
    assert!(!status.to_string().contains("scope"));
    bridge.shutdown().await;
    std::fs::remove_dir(cfg.sock.parent().unwrap()).unwrap();
    f.stop().await;
}

#[tokio::test]
async fn a_relay_bridge_keeps_endpoint_records_for_the_same_seven_days() {
    let mut f = Fixture::start().await;
    let pin = f.pin;
    let (cfg, _) = manager_config(&mut f, "retention", pin);
    let clock = clock();
    let bridge = intercom::start(cfg.clone(), clock.clone()).await.unwrap();
    relay_status(&cfg, |s| s["status"] == "connected").await;
    let db = Database::open(cfg.state_dir.join("mesh/device-ingress.sqlite3")).unwrap();
    let expiry = NOW + crate::relay::endpoint::ingress::LIFETIME_MS;
    db.execute(
        "INSERT INTO endpoint_ingress VALUES
            ('due','source',?1,'delivered',?2,'pi/target'),
            ('kept','source',?1+1,'delivered',?2,'pi/target')",
        [expiry as i64, NOW as i64],
    )
    .unwrap();
    let recorded = |id: &str| {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM endpoint_ingress WHERE id=?1)",
            [id],
            |row| row.get::<_, bool>(0),
        )
        .unwrap()
    };
    // Seven days after the first record expired, to the millisecond. The
    // link and the bridge's own collection both remove it, whichever comes
    // first, and neither touches the record that expired a millisecond later.
    clock
        .manual()
        .unwrap()
        .advance(expiry - NOW + crate::intercom::prekey::QUEUE_TTL_MS);
    tokio::time::timeout(LIMIT, async {
        while recorded("due") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("a bridge with a relay left a record past its retention on disk");
    assert!(
        recorded("kept"),
        "a record inside its retention was removed"
    );
    bridge.shutdown().await;
    std::fs::remove_dir(cfg.sock.parent().unwrap()).unwrap();
    f.stop().await;
}

type Database = rusqlite::Connection;

async fn wait_row(f: &Fixture, sql: &str, id: &str) {
    tokio::time::timeout(LIMIT, async {
        while !row(f, sql, id) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

/// The receipt the sender has verified and stored for the message it
/// submitted as `mid`: 0 none, 1 delivered, 2 read. A recipient's receipt
/// reaches the sender's sessions and its message status only after it is
/// stored here, and a stored proof is never replaced by a lesser one.
fn settled_proof(cfg: &Config, mid: &str) -> i64 {
    Database::open(cfg.state_dir.join("mesh/device-ingress.sqlite3"))
        .unwrap()
        .query_row(
            "SELECT COALESCE(MAX(proof_state),0) FROM relay_submission WHERE id=?1",
            [mid],
            |r| r.get(0),
        )
        .unwrap()
}

async fn wait_projection(cfg: &Config, mid: &str, status: &str) {
    let proof = match status {
        "delivered" => 1,
        "read" => 2,
        other => panic!("{other} is not a receipt status"),
    };
    tokio::time::timeout(LIMIT, async {
        while settled_proof(cfg, mid) < proof {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("sender did not record verified {status} proof"));
}

#[tokio::test]
async fn two_production_managers_open_queued_e2ee_after_restart_and_return_signed_receipts() {
    let mut f = Fixture::start().await;
    let pin = f.pin;
    let (sender_cfg, sender_fp) = manager_config(&mut f, "sender", pin);
    let (recv_cfg, fingerprint) = manager_config(&mut f, "receiver", pin);
    let sender = intercom::start(sender_cfg.clone(), clock()).await.unwrap();
    let mut tx = Plugin::connect(&sender, SOURCE).await;
    let recipient = intercom::start(recv_cfg.clone(), clock()).await.unwrap();
    let rx = Plugin::connect(&recipient, TARGET).await;
    let qualified = format!("{TARGET}@{fingerprint}");
    tokio::time::timeout(LIMIT, async {
        loop {
            let rows = tx.request(json!({"op":"list"})).await;
            if rows["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["id"] == TARGET && r["machine_id"] == fingerprint)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let mesh = recv_cfg.state_dir.join("mesh");
    let key_path = std::fs::read_dir(&mesh)
        .unwrap()
        .map(|x| x.unwrap().path())
        .find(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("relay-prekeys-")
        })
        .unwrap();
    assert_eq!(
        key_path.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    recipient.shutdown().await;
    drop(rx);
    wait_row(
        &f,
        "SELECT online=0 FROM devices WHERE device_id=?1",
        &fingerprint,
    )
    .await;
    let bare = tx
        .request(json!({"op":"send","to":TARGET,"body":MARKER,"from_mode":"prompting"}))
        .await;
    assert!(bare["error"].is_string());
    // CLI, MCP, and extension callers omit from_mode. The relay path must
    // normalize that public default before sealing the envelope.
    let sent = tx
        .request(json!({"op":"send","to":qualified,"body":MARKER}))
        .await;
    assert_eq!(sent["status"], "queued", "{sent}");
    assert_eq!(sent["authority"], "relay");
    assert!(sent.get("last_hop").is_none());
    let mid = sent["message_id"].as_str().unwrap();
    let opaque: Vec<u8> = Database::open(&f.db)
        .unwrap()
        .query_row(
            "SELECT payload FROM messages WHERE message_id=?1",
            [mid],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!opaque.windows(MARKER.len()).any(|b| b == MARKER.as_bytes()));
    assert_eq!(status(&f, mid).as_deref(), Some("queued"));
    let projection =
        localrpc::call_raw(&sender_cfg, json!({"op":"message_status","message_id":mid}))
            .await
            .unwrap();
    assert_eq!(projection["status"], "queued", "{projection}");
    assert_eq!(projection["authority"], "relay");
    let identity::MeshIdentity::Ready(old) = identity::load_mesh(&mesh) else {
        panic!("recipient identity unavailable")
    };
    let renewed = f
        .mesh
        .authority
        .renew(old.presentation.as_bytes(), old.device.spki(), NOW, 200_000)
        .unwrap();
    identity::install_own_member(
        &mesh,
        &old.root_spki,
        old.device.spki(),
        renewed.as_bytes(),
        NOW,
        old.not_after,
    )
    .unwrap();
    let recipient = intercom::start(recv_cfg.clone(), clock()).await.unwrap();
    let mut rx = Plugin::connect(&recipient, TARGET).await;
    let delivery = rx
        .until("the message queued before the restart", |v| {
            v["type"] == "deliver"
        })
        .await;
    assert_eq!(delivery["body"], MARKER);
    assert!(delivery.get("plaintext").is_none() && delivery.get("unverified_source").is_none());
    let qualified_source = format!("{SOURCE}@{sender_fp}");
    assert_eq!(delivery["from"], qualified_source);
    assert_eq!(delivery["reply_to"], qualified_source);
    let answered = rx
        .request(json!({"op":"send","to":delivery["reply_to"],"body":"actual reply"}))
        .await;
    assert_eq!(answered["status"], "accepted", "{answered}");
    assert_eq!(answered["authority"], "relay");
    let reply = tx
        .until("the recipient's reply", |v| v["type"] == "deliver")
        .await;
    assert_eq!(reply["body"], "actual reply");
    assert_eq!(reply["reply_to"], qualified);

    wait_status(&f, mid, "delivered").await;
    wait_projection(&sender_cfg, mid, "delivered").await;
    // Nothing has been read yet: the stored proof is the delivery.
    assert_eq!(settled_proof(&sender_cfg, mid), 1);
    let r = rx
        .request(json!({"op":"receipt","status":"read","message_id":delivery["message_id"]}))
        .await;
    assert_eq!(r["ok"], true);
    wait_status(&f, mid, "read").await;
    wait_projection(&sender_cfg, mid, "read").await;
    let read = tx
        .until("the read receipt of its message", |v| {
            v["type"] == "receipt" && v["message_id"] == mid && v["status"] == "read"
        })
        .await;
    assert_eq!(read["from"], TARGET);
    assert!(tokio::time::timeout(
        Duration::from_millis(300),
        rx.until("a second delivery", |v| v["type"] == "deliver")
    )
    .await
    .is_err());
    // Delivered, then read, and nothing after it.
    assert_eq!(settled_proof(&sender_cfg, mid), 2);

    // A CLI send has no live origin session. Force it through the relay so
    // verified recipient receipts, rather than the direct mesh path, own its
    // durable message-status projection.
    recipient.shutdown().await;
    drop(rx);
    wait_row(
        &f,
        "SELECT online=0 FROM devices WHERE device_id=?1",
        &fingerprint,
    )
    .await;
    let cli_sent = sender
        .runtime
        .send("", &qualified, "ledger-only CLI", "", "")
        .await
        .unwrap();
    assert_eq!(cli_sent["status"], "queued", "{cli_sent}");
    let cli_mid = cli_sent["message_id"].as_str().unwrap();
    let recipient = intercom::start(recv_cfg.clone(), clock()).await.unwrap();
    let mut rx = Plugin::connect(&recipient, TARGET).await;
    let cli_delivery = rx
        .until("the message the CLI sent", |v| {
            v["type"] == "deliver" && v["body"] == "ledger-only CLI"
        })
        .await;
    wait_projection(&sender_cfg, cli_mid, "delivered").await;
    tokio::time::timeout(LIMIT, async {
        loop {
            if localrpc::call_raw(
                &sender_cfg,
                json!({"op":"message_status","message_id":cli_mid}),
            )
            .await
            .unwrap()["status"]
                == "delivered"
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("CLI relay status stayed queued after a verified delivered receipt");
    let read = rx
        .request(json!({"op":"receipt","status":"read","message_id":cli_delivery["message_id"]}))
        .await;
    assert_eq!(read["ok"], true, "{read}");
    wait_projection(&sender_cfg, cli_mid, "read").await;
    tokio::time::timeout(LIMIT, async {
        loop {
            if localrpc::call_raw(
                &sender_cfg,
                json!({"op":"message_status","message_id":cli_mid}),
            )
            .await
            .unwrap()["status"]
                == "read"
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("CLI relay status stayed delivered after a verified read receipt");
    recipient.shutdown().await;
    sender.shutdown().await;
    std::fs::remove_dir(recv_cfg.sock.parent().unwrap()).unwrap();
    std::fs::remove_dir(sender_cfg.sock.parent().unwrap()).unwrap();
    f.stop().await;
}

#[tokio::test]
async fn production_relay_wrong_pin_sends_no_member_credential() {
    let mut f = Fixture::start().await;
    let mut wrong = f.pin;
    wrong[0] ^= 1;
    let (cfg, fp) = manager_config(&mut f, "bad-pin", wrong);
    let running = intercom::start(cfg.clone(), clock()).await.unwrap();
    let status = relay_status(&cfg, |r| r["status"] == "retrying").await;
    assert_eq!(status["reason"], "relay SPKI pin mismatch");
    assert!(!row(
        &f,
        "SELECT EXISTS(SELECT 1 FROM devices WHERE device_id=?1)",
        &fp
    ));
    running.shutdown().await;
    std::fs::remove_dir(cfg.sock.parent().unwrap()).unwrap();
    let phases = f.stop().await;
    assert_eq!(
        format!("{phases:?}"),
        "[ConnectionEnded]",
        "relay got TLS/Member proof"
    );
}

fn link_config(cfg: &Config) -> Arc<LinkConfig> {
    let identity::MeshIdentity::Ready(loaded) = identity::load_mesh(&cfg.state_dir.join("mesh"))
    else {
        panic!("identity missing")
    };
    Arc::new(LinkConfig {
        root: loaded.root_spki,
        device: Arc::new(loaded.device),
        credential: loaded.presentation.as_bytes().to_vec(),
    })
}

fn make_handle(cfg: &Config, config: Arc<LinkConfig>, keys: Arc<e2ee::Keys>) -> Handle {
    Handle {
        published: Default::default(),
        listing: Default::default(),
        identity_stamp: identity::mesh_stamp(&cfg.state_dir),
        directory: Arc::new(Mutex::new(
            Directory::open(&config.root, &cfg.state_dir.join("mesh"), vec![]).unwrap(),
        )),
        config,
        crypto: Crypto::Hpke(keys),
        scope: "production-test".into(),
        generation: 1,
        commands: mpsc::channel(1).0,
    }
}

fn listed_manifest(
    state: &Path,
    p: &LinkConfig,
    announcement: &[u8],
    session: &str,
) -> Result<crate::relay::wire::Listed, Invalid> {
    let manifest = Publisher {
        state,
        root: &p.root,
        device: &p.device,
        credential: &p.credential,
    }
    .publish_e2ee(
        NOW,
        vec![manifest::Row {
            id: session.into(),
            harness: "pi".into(),
            name: None,
            cwd: None,
            plaintext: None,
            endpoint: None,
        }],
        announcement,
    )?;
    Ok(crate::relay::wire::Listed {
        manifest: base64_encode(&manifest),
        member: base64_encode(&p.credential),
        online: vec![session.into()],
    })
}

#[tokio::test]
async fn production_ingress_checks_routing_collision_keys_replay_renewal_and_revocation() {
    use crate::intercom::{envelope, prekey::PrekeyRing};
    use crate::relay::wire::Deliver;
    let mut f = Fixture::start().await;
    let pin = f.pin;
    let (source, sender_fp) = manager_config(&mut f, "auth-sender", pin);
    let (target, recv_fp) = manager_config(&mut f, "auth-recipient", pin);
    let (third_cfg, _) = manager_config(&mut f, "third", pin);
    let third = link_config(&third_cfg);
    let sender = link_config(&source);
    let receiver = link_config(&target);
    let dir = target.state_dir.join("mesh");
    let source_dir = source.state_dir.join("mesh");
    let keys = Arc::new(e2ee::Keys::load(&dir, &receiver).unwrap());
    let ann = keys.publish(&receiver, NOW).unwrap();
    let other_ann = PrekeyRing::default()
        .current_or_rotate(&sender.device, &sender.credential, &sender.root, NOW)
        .unwrap();
    assert!(listed_manifest(&dir, &receiver, &other_ann, TARGET).is_err());
    let qualified = format!("{TARGET}@{recv_fp}");
    let mut route_dir = Directory::open(&sender.root, &source_dir, vec![]).unwrap();
    let listed = listed_manifest(&dir, &receiver, &ann, TARGET).unwrap();
    let mut substituted = listed.clone();
    substituted.member = base64_encode(&sender.credential);
    route_dir.refresh(vec![substituted], NOW).unwrap();
    assert!(route_dir.resolve(&qualified, NOW).is_err());
    route_dir.refresh(vec![listed], NOW).unwrap();
    let pinned = route_dir.resolve(&qualified, NOW).unwrap();
    let mut absent = PrekeyRing::default();
    let absent = absent
        .current_or_rotate(&receiver.device, &receiver.credential, &receiver.root, NOW)
        .unwrap();
    route_dir
        .refresh(
            vec![listed_manifest(&dir, &receiver, &absent, TARGET).unwrap()],
            NOW,
        )
        .unwrap();
    let unretained = route_dir.resolve(&qualified, NOW).unwrap();
    assert!(!route_dir.still_pinned(&pinned, NOW));
    let handle = make_handle(&target, receiver.clone(), keys.clone());
    let make_delivery_from = |sender: &LinkConfig, id: &str, target: &Target, from: &str| {
        let sender_cred =
            envelope::VerifiedDevice::verify(&sender.root, &sender.credential, NOW).unwrap();
        let routing = Routing {
            message_id: id.into(),
            expected_recipient_device_id: target.device().into(),
            to_session: target.session().into(),
            from_session: Some(from.into()),
            reply_to: Some(SOURCE.into()),
            from_mode: "prompting".into(),
            created_at_ms: NOW,
            expires_at_ms: sender_cred.not_after_ms(),
        };
        let bytes = e2ee::seal(sender, target, &routing, MARKER, NOW).unwrap();
        let sub = Submission::sign(
            &sender.root,
            &sender.device,
            &sender.credential,
            routing.clone(),
            bytes.as_bytes(),
        )
        .unwrap();
        Deliver {
            origin_device_id: sender_fp.clone(),
            member: sub.member,
            opaque: sub.opaque,
            routing,
            dispatch_deadline_ms: u64::MAX,
        }
    };
    let make_delivery = |sender: &LinkConfig, id: &str, target: &Target| {
        make_delivery_from(sender, id, target, SOURCE)
    };
    let (rt, mut rx) = manager(&target.state_dir, TARGET);
    assert!(e2ee::validate(
        &rt,
        &handle,
        &keys,
        &make_delivery_from(&sender, "different-origin", &pinned, "pi/another")
    )
    .await
    .is_err());
    // A definitive local refusal must leave the exact queued ciphertext usable.
    let retry = serde_json::to_vec(&make_delivery(&sender, "temporarily-absent", &pinned)).unwrap();
    let copy = || serde_json::from_slice::<Deliver>(&retry).unwrap();
    let (verified, label, frame, _) = e2ee::validate(&rt, &handle, &keys, &copy()).await.unwrap();
    let session = rt.state.lock().unwrap().sessions.remove(TARGET).unwrap();
    assert_eq!(
        rt.inject_replay(verified, &label, &frame).await,
        replay::InjectionOutcome::RetryableNoWrite
    );
    rt.state
        .lock()
        .unwrap()
        .sessions
        .insert(TARGET.into(), session);
    let (verified, label, frame, _) = e2ee::validate(&rt, &handle, &keys, &copy()).await.unwrap();
    let observe = async {
        let push = next(&mut rx).await;
        assert_eq!(push.value["body"], MARKER);
        push.written.unwrap().send(Ok(())).unwrap();
    };
    tokio::join!(rt.inject_replay(verified, &label, &frame), observe);
    assert!(e2ee::validate(&rt, &handle, &keys, &copy()).await.is_err());

    // Closing the local enqueue channel proves no write even after the
    // durable injection reservation; an error after enqueue does not.
    let delivery = make_delivery(&sender, "write-boundary", &pinned);
    let (dead, dead_rx) = mpsc::channel(1);
    drop(dead_rx);
    let live = {
        let mut state = rt.state.lock().unwrap();
        std::mem::replace(&mut state.sessions.get_mut(TARGET).unwrap().tx, dead)
    };
    let (verified, label, frame, _) = e2ee::validate(&rt, &handle, &keys, &delivery)
        .await
        .unwrap();
    assert_eq!(
        rt.inject_replay(verified, &label, &frame).await,
        replay::InjectionOutcome::RetryableNoWrite
    );
    rt.state
        .lock()
        .unwrap()
        .sessions
        .get_mut(TARGET)
        .unwrap()
        .tx = live;
    let (verified, label, frame, _) = e2ee::validate(&rt, &handle, &keys, &delivery)
        .await
        .unwrap();
    let observe = async {
        let push = next(&mut rx).await;
        push.written
            .unwrap()
            .send(Err("writer failed after dequeue".into()))
            .unwrap();
    };
    let (result, ()) = tokio::join!(rt.inject_replay(verified, &label, &frame), observe);
    assert_eq!(result, replay::InjectionOutcome::Uncertain);
    assert!(e2ee::validate(&rt, &handle, &keys, &delivery)
        .await
        .is_err());

    // A blocked target's second delivery cannot overtake it or prevent a
    // different target from completing. Exercise the actual relay worker.
    let other = "pi/unrelated";
    let (other_tx, mut other_rx) = mpsc::channel(1);
    rt.state.lock().unwrap().sessions.insert(
        other.into(),
        Session {
            value: json!({"id":other,"harness":"pi"}),
            owner: 2,
            epoch: 1,
            tx: other_tx,
            disconnect: None,
            caps: Default::default(),
            idle_since: None,
        },
    );
    route_dir
        .refresh(
            vec![listed_manifest(&dir, &receiver, &ann, other).unwrap()],
            NOW,
        )
        .unwrap();
    let other_target = route_dir
        .resolve(&format!("{other}@{recv_fp}"), NOW)
        .unwrap();
    let (lanes, mut lane_failures) = relay_lanes(&rt, &handle);
    let full = crate::intercom::delivery::Lanes::new(
        crate::intercom::delivery::LaneCaps {
            workers: 1,
            per_key: 1,
            keys: 1,
            budget: 1,
            max_items: 0,
        },
        |_| 1,
        Arc::new(|_: LaneItem| Box::pin(async {})),
        Arc::new(|_| {}),
    );
    assert!(enqueue_relay_delivery(
        &full,
        make_delivery(&sender, "lane-full", &pinned),
        Slot::default(),
    )
    .is_err());
    full.shutdown().await;
    assert!(lanes
        .push(
            TARGET,
            (
                make_delivery(&sender, "first-lane-item", &pinned),
                Slot::default()
            )
        )
        .is_ok());
    let first = next(&mut rx).await;
    assert!(lanes
        .push(
            TARGET,
            (
                make_delivery(&sender, "second-lane-item", &pinned),
                Slot::default()
            )
        )
        .is_ok());
    assert!(lanes
        .push(
            other,
            (
                make_delivery(&sender, "unrelated-lane-item", &other_target),
                Slot::default()
            )
        )
        .is_ok());
    let unrelated = next(&mut other_rx).await;
    assert_eq!(unrelated.value["session_id"], other);
    unrelated.written.unwrap().send(Ok(())).unwrap();
    assert!(
        rx.try_recv().is_err(),
        "second item overtook the pending write"
    );
    first.written.unwrap().send(Ok(())).unwrap();
    let second = next(&mut rx).await;
    assert_eq!(second.value["session_id"], TARGET);
    second.written.unwrap().send(Ok(())).unwrap();
    tokio::time::timeout(LIMIT, async {
        loop {
            let outbox = rt
                .with_ingress(|db| db.receipts(&handle.scope, NOW))
                .unwrap()
                .unwrap();
            if ["first-lane-item", "second-lane-item", "unrelated-lane-item"]
                .iter()
                .all(|mid| {
                    outbox
                        .iter()
                        .any(|receipt| receipt.route.0.id == *mid && receipt.status == "delivered")
                })
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    // A definitive local no-write must make the live relay generation retire
    // so its server-side claim can be released. The exact delivery remains
    // reusable and does not overtake earlier work in its target lane.
    let retryable = make_delivery(&sender, "lane-no-write", &pinned);
    let (dead, dead_rx) = mpsc::channel(1);
    drop(dead_rx);
    let live = {
        let mut state = rt.state.lock().unwrap();
        std::mem::replace(&mut state.sessions.get_mut(TARGET).unwrap().tx, dead)
    };
    assert!(lanes
        .push(TARGET, (retryable.clone(), Slot::default()))
        .is_ok());
    let failed = tokio::time::timeout(LIMIT, lane_failures.recv())
        .await
        .unwrap();
    assert!(relay_delivery_failed(failed).is_err());
    rt.state
        .lock()
        .unwrap()
        .sessions
        .get_mut(TARGET)
        .unwrap()
        .tx = live;
    // It comes again on the next connection, which has lanes of its own.
    lanes.shutdown().await;
    let (lanes, _lane_failures) = relay_lanes(&rt, &handle);
    assert!(lanes.push(TARGET, (retryable, Slot::default())).is_ok());
    let retried = next(&mut rx).await;
    assert_eq!(retried.value["body"], MARKER);
    retried.written.unwrap().send(Ok(())).unwrap();
    lanes.shutdown().await;
    assert!(
        e2ee::validate(
            &rt,
            &handle,
            &keys,
            &make_delivery(&sender, "lane-no-write", &pinned)
        )
        .await
        .is_err(),
        "settled retry remained replayable"
    );

    // What the checks refuse stays refused, and the link stays: a forged
    // message and one already opened are followed by the next one.
    let (lanes, mut failures) = relay_lanes(&rt, &handle);
    let mut forged = make_delivery(&sender, "forged", &pinned);
    forged.routing.to_session = "pi/elsewhere".into();
    for delivery in [
        forged,
        make_delivery(&sender, "lane-no-write", &pinned),
        make_delivery(&sender, "after-refused", &pinned),
    ] {
        assert!(lanes.push(TARGET, (delivery, Slot::default())).is_ok());
    }
    next(&mut rx).await.written.unwrap().send(Ok(())).unwrap();
    assert!(failures.try_recv().is_err(), "a refusal ended the link");
    assert!(rx.try_recv().is_err());
    // A ledger that cannot be written refuses nothing.
    let ledger = rusqlite::Connection::open(dir.join("device-ingress.sqlite3")).unwrap();
    ledger
        .execute_batch(
            "UPDATE meta SET floor=0;
             CREATE TRIGGER full BEFORE UPDATE ON meta BEGIN SELECT RAISE(ABORT,'full'); END;",
        )
        .unwrap();
    assert!(lanes
        .push(TARGET, (make_delivery(&sender, "no-clock", &pinned), Slot::default()))
        .is_ok());
    let failed = tokio::time::timeout(LIMIT, failures.recv())
        .await
        .expect("the delivery was not left to be retried");
    assert!(failed.is_some());
    ledger.execute_batch("DROP TRIGGER full;").unwrap();
    lanes.shutdown().await;


    // Its refused proof must not retire the healthy relay connection.
    let conflict_id = "terminal-digest-conflict";
    let conflict_key = Key {
        root: identity::fingerprint(&receiver.root),
        origin: sender_fp.clone(),
        id: conflict_id.into(),
    };
    let conflict_semantics = Semantics {
        target: TARGET,
        from: SOURCE,
        reply_to: SOURCE,
        mode: "prompting",
        body: "different direct body",
        lifetime: Lifetime {
            created_at_ms: NOW,
            expires_at_ms: envelope::VerifiedDevice::verify(&sender.root, &sender.credential, NOW)
                .unwrap()
                .not_after_ms(),
        },
    };
    let Reservation::New(conflict_attempt) = rt
        .with_ingress(|db| {
            db.reserve(
                conflict_key,
                &conflict_semantics,
                PathTaken::Direct {
                    generation: 1,
                    epoch: "test-direct-epoch".into(),
                },
                NOW,
            )
        })
        .unwrap()
        .unwrap()
    else {
        panic!("failed to seed direct conflict")
    };
    rt.with_ingress(|db| db.finish(&conflict_attempt, Ok(Proven::Delivered)))
        .unwrap()
        .unwrap();
    let conflict_delivery = make_delivery(&sender, conflict_id, &pinned);
    let (verified_conflict, _, conflict_frame, _) =
        e2ee::validate(&rt, &handle, &keys, &conflict_delivery)
            .await
            .unwrap();
    assert!(verified_conflict.lifetime.boundary().is_some());
    let actual_semantics = Semantics {
        target: str_field(&conflict_frame, "session_id"),
        from: str_field(&conflict_frame, "from"),
        reply_to: str_field(&conflict_frame, "reply_to"),
        mode: str_field(&conflict_frame, "from_mode"),
        body: str_field(&conflict_frame, "body"),
        lifetime: verified_conflict.lifetime,
    };
    assert_eq!(
        rt.with_ingress(|db| {
            db.reserve(
                verified_conflict.key.clone(),
                &actual_semantics,
                verified_conflict.path.clone(),
                NOW,
            )
        })
        .unwrap()
        .unwrap(),
        Reservation::Conflict
    );
    rt.with_ingress(|db| db.release_open(&verified_conflict.key))
        .unwrap()
        .unwrap();
    let (conflict_lanes, mut conflict_failures) = relay_lanes(&rt, &handle);
    assert!(conflict_lanes
        .push(TARGET, (conflict_delivery, Slot::default()))
        .is_ok());
    tokio::time::timeout(LIMIT, async {
        loop {
            let refused = rusqlite::Connection::open(
                rt.cfg.state_dir.join("mesh/device-ingress.sqlite3"),
            )
            .unwrap()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM receipt_outbox WHERE id=?1 AND status='refused')",
                [conflict_id],
                |row| row.get::<_, bool>(0),
            )
            .unwrap();
            if refused {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), conflict_failures.recv())
            .await
            .is_err(),
        "terminal digest conflict tore down the relay delivery worker"
    );
    conflict_lanes.shutdown().await;

    let exact_routing = make_delivery(&sender, "outer-mismatch", &pinned);
    let exact_routing_wire = serde_json::to_vec(&exact_routing).unwrap();
    let mut mismatch = exact_routing;
    mismatch.routing.to_session = "pi/wrong".into();
    assert!(e2ee::validate(&rt, &handle, &keys, &mismatch)
        .await
        .is_err());
    assert!(
        e2ee::validate(
            &rt,
            &handle,
            &keys,
            &serde_json::from_slice(&exact_routing_wire).unwrap()
        )
        .await
        .is_ok(),
        "bad outer routing must not spend the open"
    );
    assert!(e2ee::validate(
        &rt,
        &handle,
        &keys,
        &make_delivery(&sender, "not-retained", &unretained)
    )
    .await
    .is_err());
    let exact = make_delivery(&sender, "once", &pinned);
    let exact_wire = serde_json::to_vec(&exact).unwrap();
    assert!(!exact_wire
        .windows(MARKER.len())
        .any(|b| b == MARKER.as_bytes()));
    let (_, _, frame, _) = e2ee::validate(&rt, &handle, &keys, &exact).await.unwrap();
    assert_eq!(
        frame["body"], MARKER,
        "untrusted relay time cannot prune the ring"
    );
    let renewed = f
        .mesh
        .authority
        .renew(&sender.credential, sender.device.spki(), NOW, 200_000)
        .unwrap();
    let newer = LinkConfig {
        root: sender.root.clone(),
        device: sender.device.clone(),
        credential: renewed.as_bytes().to_vec(),
    };
    let old_ann = PrekeyRing::default()
        .current_or_rotate(&sender.device, &sender.credential, &sender.root, NOW)
        .unwrap();
    let third_ann = PrekeyRing::default()
        .current_or_rotate(&third.device, &third.credential, &third.root, NOW)
        .unwrap();
    handle
        .directory
        .lock()
        .unwrap()
        .refresh(
            vec![
                listed_manifest(&source_dir, &sender, &old_ann, SOURCE).unwrap(),
                listed_manifest(
                    &third_cfg.state_dir.join("mesh"),
                    &third,
                    &third_ann,
                    SOURCE,
                )
                .unwrap(),
            ],
            NOW,
        )
        .unwrap();
    let collision_delivery = make_delivery(&newer, "local-origin-collision", &pinned);
    let collision_wire = serde_json::to_vec(&collision_delivery).unwrap();
    let collision = json!({"id":SOURCE,"harness":"pi"});
    let local_sender = {
        let state = rt.state.lock().unwrap();
        let target = &state.sessions[TARGET];
        Session {
            value: collision,
            tx: target.tx.clone(),
            owner: target.owner,
            epoch: target.epoch,
            disconnect: None,
            caps: Default::default(),
            idle_since: None,
        }
    };
    rt.state
        .lock()
        .unwrap()
        .sessions
        .insert(SOURCE.into(), local_sender);
    let (collision_lanes, mut collision_failures) = relay_lanes(&rt, &handle);
    assert!(collision_lanes
        .push(TARGET, (collision_delivery, Slot::default()))
        .is_ok());
    tokio::time::timeout(LIMIT, async {
        loop {
            let refused = rusqlite::Connection::open(rt.cfg.state_dir.join("mesh/device-ingress.sqlite3"))
                .unwrap()
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM receipt_outbox WHERE id='local-origin-collision' AND status='refused')",
                    [],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap();
            if refused {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), collision_failures.recv())
            .await
            .is_err(),
        "terminal collision tore down the relay delivery worker"
    );
    collision_lanes.shutdown().await;
    rt.state.lock().unwrap().sessions.remove(SOURCE);
    assert!(
        e2ee::validate(
            &rt,
            &handle,
            &keys,
            &serde_json::from_slice(&collision_wire).unwrap(),
        )
        .await
        .is_err(),
        "terminal refusal allowed a second HPKE open",
    );
    assert!(
        rx.try_recv().is_err(),
        "refused replay reached local injection"
    );
    let (third_link, _third) = install_mesh(&rt, third.device.spki(), &third.root, "third", SOURCE);
    let (_, _, _, local_collision) = e2ee::validate(
        &rt,
        &handle,
        &keys,
        &make_delivery(&newer, "malicious-directory-collision", &pinned),
    )
    .await
    .unwrap();
    assert!(
        !local_collision,
        "another peer's directory listing silenced the authenticated sender"
    );
    rt.state
        .lock()
        .unwrap()
        .links
        .get_mut(third_link)
        .connection
        .directory
        .clear();
    let newer_ann = PrekeyRing::default()
        .current_or_rotate(&newer.device, &newer.credential, &newer.root, NOW)
        .unwrap();
    handle
        .directory
        .lock()
        .unwrap()
        .refresh(
            vec![listed_manifest(&source_dir, &newer, &newer_ann, SOURCE).unwrap()],
            NOW,
        )
        .unwrap();
    let rekeyed = make_delivery(&newer, "rekeyed-same-session", &pinned);
    let rekeyed_wire = serde_json::to_vec(&rekeyed).unwrap();
    let redeliver = || serde_json::from_slice::<Deliver>(&rekeyed_wire).unwrap();
    let (_, _, frame, local_collision) = e2ee::validate(&rt, &handle, &keys, &redeliver())
        .await
        .unwrap();
    assert_eq!(frame["body"], MARKER);
    assert!(
        !local_collision,
        "renewed credential with the same session id was rejected"
    );
    assert!(e2ee::validate(&rt, &handle, &keys, &redeliver())
        .await
        .is_err());
    assert!(e2ee::validate(
        &rt,
        &handle,
        &keys,
        &make_delivery(&sender, "older-credential", &pinned)
    )
    .await
    .is_ok());
    drop(rt);
    drop(handle);
    let (reopened, _rx) = manager(&target.state_dir, TARGET);
    let keys = Arc::new(e2ee::Keys::load(&dir, &receiver).unwrap());
    let handle = make_handle(&target, receiver, keys.clone());
    // An omitted sender's older credential is still valid on its own chain.
    handle
        .directory
        .lock()
        .unwrap()
        .refresh(vec![], NOW)
        .unwrap();
    assert!(e2ee::validate(
        &reopened,
        &handle,
        &keys,
        &make_delivery(&sender, "older-after-reopen", &pinned)
    )
    .await
    .is_ok());
    assert!(e2ee::validate(
        &reopened,
        &handle,
        &keys,
        &serde_json::from_slice(&exact_wire).unwrap()
    )
    .await
    .is_err());

    let (root_rt, _root_rx) = manager(&f.temp.0, TARGET);
    let root_config = link_config(&root_rt.cfg);
    let root_keys = Arc::new(e2ee::Keys::load(&f.temp.0.join("mesh"), &root_config).unwrap());
    let root_announcement = root_keys.publish(&root_config, NOW).unwrap();
    let root_handle = make_handle(&root_rt.cfg, root_config.clone(), root_keys.clone());
    let sender_query = format!("{SOURCE}@{sender_fp}");
    root_handle
        .directory
        .lock()
        .unwrap()
        .refresh(
            vec![
                listed_manifest(&source_dir, &newer, &newer_ann, SOURCE).unwrap(),
                listed_manifest(
                    &f.temp.0.join("mesh"),
                    &root_config,
                    &root_announcement,
                    TARGET,
                )
                .unwrap(),
            ],
            NOW,
        )
        .unwrap();
    let root_query = format!(
        "{TARGET}@{}",
        identity::fingerprint(root_config.device.spki())
    );
    let root_target = root_handle
        .resolve_target(&root_rt, &root_query, NOW)
        .unwrap()
        .unwrap();
    assert!(root_handle
        .resolve_target(&root_rt, &sender_query, NOW)
        .unwrap()
        .is_some());
    let accepted = make_delivery(&sender, "before-revocation", &root_target);
    assert!(
        e2ee::validate(&root_rt, &root_handle, &root_keys, &accepted)
            .await
            .is_ok()
    );

    f.mesh.authority.revoke(sender.device.spki()).unwrap();
    assert!(root_handle
        .resolve_target(&root_rt, &sender_query, NOW)
        .is_err());
    let revoked = make_delivery(&sender, "after-revocation", &root_target);
    assert!(e2ee::validate(&root_rt, &root_handle, &root_keys, &revoked)
        .await
        .is_err());
    f.stop().await;
}

#[tokio::test]
async fn production_expired_member_waits_for_renewal_on_short_backoff() {
    let mut f = Fixture::start().await;
    let pin = f.pin;
    let (cfg, fp) = manager_config(&mut f, "expired", pin);
    let expiry = match identity::load_mesh(&cfg.state_dir.join("mesh")) {
        identity::MeshIdentity::Ready(loaded) => loaded.not_after,
        _ => panic!("identity missing"),
    };
    let clock = clock();
    clock.resume_at(expiry);
    let running = intercom::start(cfg.clone(), clock).await.unwrap();
    let status = relay_status(&cfg, |r| r["status"] == "retrying").await;
    assert_eq!(status["reason"], "mesh Member expired; waiting for renewal");
    assert_eq!(status["retryAt"], expiry + 1000);
    assert!(!row(
        &f,
        "SELECT EXISTS(SELECT 1 FROM devices WHERE device_id=?1)",
        &fp
    ));
    running.shutdown().await;
    std::fs::remove_dir(cfg.sock.parent().unwrap()).unwrap();
    let phases = f.stop().await;
    assert!(
        phases.iter().all(|phase| matches!(
            phase,
            crate::relay::serve::Phase::TlsProof | crate::relay::serve::Phase::ConnectionEnded
        )),
        "{phases:?}"
    );
}

#[tokio::test]
async fn production_first_onboards_and_renews_over_relay_only() {
    let mut f = Fixture::start().await;
    let endpoint = format!("wss://{}/relay/v1", f.addr);
    let key: String = f.pin.iter().map(|b| format!("{b:02x}")).collect();

    let root_sockdir = std::env::temp_dir().join(format!("m2-root-{}", &rpc_id()[..8]));
    let root_sock = root_sockdir.join("s.sock");
    std::fs::write(
        f.temp.0.join("config.json"),
        json!({
            "messaging": {
                "sock": root_sock,
                "stateDir": f.temp.0,
                "mesh": { "listen": "127.0.0.1:0" },
                "relay": { "url": endpoint, "key": key }
            }
        })
        .to_string(),
    )
    .unwrap();
    let root_cfg = Config::load(&f.temp.0, &cli::Options::without_overrides()).unwrap();
    let root_running = intercom::start(root_cfg.clone(), f.clock.clone())
        .await
        .unwrap();
    relay_status(&root_cfg, |r| r["status"] == "connected").await;

    let invite = f
        .mesh
        .authority
        .create_invite(NOW, 3_600_000, vec![])
        .unwrap();
    let leaf_state = f.temp.0.join("leaf-relay-state");
    let leaf_mesh = leaf_state.join("mesh");
    identity::join_local(&leaf_mesh, invite.expose_secret(), "leaf-relay", NOW).unwrap();
    let initial = match identity::load_mesh(&leaf_mesh) {
        identity::MeshIdentity::Ready(loaded) => loaded,
        _ => panic!("leaf identity missing"),
    };
    assert_eq!(initial.kind, identity::CredentialKind::First);

    let leaf_sockdir = std::env::temp_dir().join(format!("m2-leaf-{}", &rpc_id()[..8]));
    let leaf_sock = leaf_sockdir.join("s.sock");
    std::fs::write(
        leaf_state.join("config.json"),
        json!({
            "messaging": {
                "sock": leaf_sock,
                "stateDir": leaf_state,
                "mesh": { "listen": "127.0.0.1:0" },
                "relay": { "url": endpoint, "key": key }
            }
        })
        .to_string(),
    )
    .unwrap();
    let leaf_cfg = Config::load(&leaf_state, &cli::Options::without_overrides()).unwrap();
    let leaf_running = intercom::start(leaf_cfg.clone(), f.clock.clone())
        .await
        .unwrap();
    relay_status(&leaf_cfg, |r| r["status"] == "connected").await;

    let onboarded = match identity::load_mesh(&leaf_mesh) {
        identity::MeshIdentity::Ready(loaded) => loaded,
        _ => panic!("leaf identity missing after onboarding"),
    };
    assert_eq!(onboarded.kind, identity::CredentialKind::Member);
    assert!(onboarded.not_after > NOW);
    leaf_running.shutdown().await;
    root_running.shutdown().await;

    // Advance relay + root + leaf clock past Member expiry and verify Relay-only renewal.
    f.clock.resume_at(onboarded.not_after);
    let root_running = intercom::start(root_cfg.clone(), f.clock.clone())
        .await
        .unwrap();
    relay_status(&root_cfg, |r| r["status"] == "connected").await;
    let leaf_renewing = intercom::start(leaf_cfg.clone(), f.clock.clone())
        .await
        .unwrap();
    relay_status(&leaf_cfg, |r| r["status"] == "connected").await;
    let renewed = match identity::load_mesh(&leaf_mesh) {
        identity::MeshIdentity::Ready(loaded) => loaded,
        _ => panic!("leaf identity missing after renewal"),
    };
    assert_eq!(renewed.kind, identity::CredentialKind::Member);
    assert!(renewed.not_after > onboarded.not_after);

    leaf_renewing.shutdown().await;
    root_running.shutdown().await;
    std::fs::remove_dir(leaf_sock.parent().unwrap()).unwrap();
    std::fs::remove_dir(root_sock.parent().unwrap()).unwrap();
    let _ = f.stop().await;
}

#[tokio::test]
async fn waking_does_not_make_a_refused_relay_link_knock_again() {
    let mut f = Fixture::start().await;
    let mut wrong = f.pin;
    wrong[0] ^= 1;
    let (cfg, _) = manager_config(&mut f, "woken-refused", wrong);
    let running = intercom::start(cfg.clone(), clock()).await.unwrap();
    relay_status(&cfg, |r| r["status"] == "retrying").await;
    running.runtime.woke();
    // The wait between attempts looks at this every second.
    tokio::time::sleep(Duration::from_secs(3)).await;
    running.shutdown().await;
    std::fs::remove_dir(cfg.sock.parent().unwrap()).unwrap();
    let phases = f.stop().await;
    assert_eq!(format!("{phases:?}"), "[ConnectionEnded]", "it dialled again");
}

#[tokio::test]
async fn a_started_daemon_watches_for_a_wake() {
    let mut f = Fixture::start().await;
    let pin = f.pin;
    let (cfg, _) = manager_config(&mut f, "wake-watch", pin);
    let clock = clock();
    let running = intercom::start(cfg.clone(), clock.clone()).await.unwrap();
    tokio::time::timeout(LIMIT, async {
        let manual = clock.manual().unwrap();
        while !manual.status().pending.iter().any(|timer| timer.label == "intercom-wake") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("nothing watches for a wake");
    running.shutdown().await;
    std::fs::remove_dir(cfg.sock.parent().unwrap()).unwrap();
    f.stop().await;
}

/// A storage fault while a delivery is opened leaves it at the relay. It comes
/// again once the fault clears, ahead of what was sent after it, and once.
#[tokio::test]
async fn a_storage_fault_while_opening_leaves_the_delivery_to_be_retried() {
    for fault in ["reserve", "persist"] {
        let mut f = Fixture::start().await;
        let pin = f.pin;
        let (sender_cfg, _) = manager_config(&mut f, "fault-sender", pin);
        let (recv_cfg, fingerprint) = manager_config(&mut f, "fault-receiver", pin);
        let sender = intercom::start(sender_cfg.clone(), clock()).await.unwrap();
        let mut tx = Plugin::connect(&sender, SOURCE).await;
        let recipient = intercom::start(recv_cfg.clone(), clock()).await.unwrap();
        let mut rx = Plugin::connect(&recipient, TARGET).await;
        let qualified = format!("{TARGET}@{fingerprint}");
        tokio::time::timeout(LIMIT, async {
            loop {
                let rows = tx.request(json!({"op":"list"})).await;
                if rows["sessions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r["id"] == TARGET && r["machine_id"] == fingerprint)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        // The connection the recipient has now, if it has one.
        let generation = || {
            let state = recipient.runtime.state.lock().unwrap();
            state.incoming.replay.relay.as_ref().map(|h| h.generation)
        };
        let mesh = recv_cfg.state_dir.join("mesh");
        let key_path = std::fs::read_dir(&mesh)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.to_string_lossy().contains("relay-prekeys-"))
            .unwrap();
        let aside = mesh.join("prekeys.aside");
        let ledger = rusqlite::Connection::open(mesh.join("device-ingress.sqlite3")).unwrap();
        if fault == "reserve" {
            ledger
                .execute_batch(
                    "CREATE TRIGGER full BEFORE INSERT ON relay_open
                     BEGIN SELECT RAISE(ABORT,'full'); END;",
                )
                .unwrap();
        } else {
            std::fs::rename(&key_path, &aside).unwrap();
            std::fs::create_dir(&key_path).unwrap();
        }
        let send = |body: &str| json!({"op":"send","to":qualified,"body":body});
        let sent = tx.request(send("first")).await;
        assert_eq!(sent["ok"], true, "{fault}: {sent}");
        // Reconnects back off while the fault stays: 1, 2, 4 and 8 seconds.
        let held = Duration::from_secs(if fault == "reserve" { 8 } else { 1 });
        let mut connections = std::collections::HashSet::new();
        let started = std::time::Instant::now();
        while started.elapsed() < held {
            connections.extend(generation());
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(connections.len() <= 5, "{fault}: {connections:?}");
        eprintln!("{fault}: connections while the fault held: {}", connections.len());
        if fault == "reserve" {
            ledger.execute_batch("DROP TRIGGER full;").unwrap();
        } else {
            std::fs::remove_dir(&key_path).unwrap();
            std::fs::rename(&aside, &key_path).unwrap();
        }
        let sent = tx.request(send("second")).await;
        assert_eq!(sent["ok"], true, "{fault}: {sent}");
        let mut bodies = Vec::new();
        let all = tokio::time::timeout(Duration::from_secs(40), async {
            while bodies.len() < 2 {
                let v = rx.pushed.recv().await.unwrap();
                if v["type"] == "deliver" {
                    bodies.push(v["body"].as_str().unwrap().to_owned());
                }
            }
        })
        .await;
        assert!(all.is_ok(), "{fault}: only {bodies:?} arrived");
        assert_eq!(bodies, ["first", "second"], "{fault}");
        assert!(tokio::time::timeout(
            Duration::from_millis(300),
            rx.until("a second delivery", |v| v["type"] == "deliver")
        )
        .await
        .is_err());
        recipient.shutdown().await;
        sender.shutdown().await;
        std::fs::remove_dir(recv_cfg.sock.parent().unwrap()).unwrap();
        std::fs::remove_dir(sender_cfg.sock.parent().unwrap()).unwrap();
        f.stop().await;
    }
}
