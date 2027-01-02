//! A read receipt that reaches the relay with no delivered receipt before it.
use super::*;

/// How long nothing more may arrive for it to count as nothing.
const QUIET: Duration = Duration::from_millis(300);

/// Where one relayed message stands at the relay, at its sender and at its
/// recipient.
#[derive(Debug, PartialEq)]
struct Standing {
    /// The relay's status of the message.
    relay: Option<String>,
    /// The recipient proofs the relay recorded for it, oldest first.
    proofs: String,
    /// The proof the sender verified and stored: 0 none, 1 delivered, 2 read.
    sender: i64,
    /// The recipient's own record of the message: 3 delivered, 4 read.
    recipient: i64,
    /// The receipts for it that the recipient still has to get to the relay.
    unsent: i64,
}

impl Standing {
    /// Read, with the read receipt as the only proof there ever was.
    fn read() -> Self {
        Self {
            relay: Some("read".into()),
            proofs: "read".into(),
            sender: 2,
            recipient: 4,
            unsent: 0,
        }
    }

    fn of(f: &Fixture, sender: &Config, recipient: &Config, mid: &str) -> Self {
        let proofs = Database::open(&f.db)
            .unwrap()
            .query_row(
                "SELECT COALESCE(group_concat(status), '') FROM (
                   SELECT status FROM message_events
                   WHERE message_id=?1 AND recipient_proof IS NOT NULL ORDER BY id)",
                [mid],
                |r| r.get(0),
            )
            .unwrap();
        let (recipient, unsent) = ledger(recipient)
            .query_row(
                "SELECT (SELECT COALESCE(MAX(state),0) FROM ingress WHERE id=?1),
                        (SELECT COUNT(*) FROM receipt_outbox WHERE id=?1)",
                [mid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        Self {
            relay: status(f, mid),
            proofs,
            sender: settled_proof(sender, mid),
            recipient,
            unsent,
        }
    }

    /// Waits for `self`, and returns what there is instead when it does not
    /// come.
    async fn reached(&self, f: &Fixture, sender: &Config, recipient: &Config, mid: &str) -> Self {
        let give_up = tokio::time::Instant::now() + LIMIT;
        loop {
            let now = Self::of(f, sender, recipient, mid);
            if now == *self || tokio::time::Instant::now() >= give_up {
                return now;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

fn ledger(cfg: &Config) -> Database {
    Database::open(cfg.state_dir.join("mesh/device-ingress.sqlite3")).unwrap()
}

/// How often the recipient has tried to send its `status` receipt for the
/// message, or `None` once that receipt is no longer waiting to be sent.
fn attempts(cfg: &Config, mid: &str, status: &str) -> Option<i64> {
    use rusqlite::OptionalExtension as _;
    ledger(cfg)
        .query_row(
            "SELECT attempts FROM receipt_outbox WHERE id=?1 AND status=?2",
            [mid, status],
            |r| r.get(0),
        )
        .optional()
        .unwrap()
}

async fn sent(cfg: &Config, mid: &str, status: &str) {
    tokio::time::timeout(LIMIT, async {
        while attempts(cfg, mid, status).is_some() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the {status} receipt never left the recipient"));
}

/// Two bridges on one relay, each with a pi session, from the moment the
/// sender lists the recipient's session.
struct Pair {
    f: Fixture,
    sender_cfg: Config,
    recv_cfg: Config,
    sender: intercom::Running,
    recipient: intercom::Running,
    tx: Plugin,
    rx: Plugin,
    /// The frames pushed to the recipient's session. The test, not the
    /// session's connection, says when the write of each one is done.
    writes: mpsc::Receiver<LocalPush>,
    _connection: mpsc::Sender<LocalPush>,
    target: String,
}

impl Pair {
    async fn start() -> Self {
        let mut f = Fixture::start().await;
        let pin = f.pin;
        let (sender_cfg, _) = manager_config(&mut f, "sender", pin);
        let (recv_cfg, fingerprint) = manager_config(&mut f, "receiver", pin);
        let sender = intercom::start(sender_cfg.clone(), clock()).await.unwrap();
        let mut tx = Plugin::connect(&sender, SOURCE).await;
        let recipient = intercom::start(recv_cfg.clone(), clock()).await.unwrap();
        let rx = Plugin::connect(&recipient, TARGET).await;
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
        .expect("the sender never listed the recipient's session");
        let (held, writes) = mpsc::channel(8);
        let connection = std::mem::replace(
            &mut recipient
                .runtime
                .state
                .lock()
                .unwrap()
                .sessions
                .get_mut(TARGET)
                .unwrap()
                .tx,
            held,
        );
        Self {
            f,
            sender_cfg,
            recv_cfg,
            sender,
            recipient,
            tx,
            rx,
            writes,
            _connection: connection,
            target: format!("{TARGET}@{fingerprint}"),
        }
    }

    /// Sends a message, and returns its id with the frame the recipient's
    /// session was pushed, the write of which is not done yet.
    async fn send(&mut self) -> (String, LocalPush) {
        let sent = self
            .tx
            .request(json!({"op":"send","to":self.target,"body":MARKER}))
            .await;
        assert_eq!(sent["status"], "accepted", "{sent}");
        let push = tokio::time::timeout(LIMIT, self.writes.recv())
            .await
            .expect("the recipient's session was not pushed the message")
            .unwrap();
        assert_eq!(push.value["body"], MARKER);
        (sent["message_id"].as_str().unwrap().to_owned(), push)
    }

    /// The recipient's session reports that it has read `push`.
    async fn read(&mut self, push: &LocalPush) {
        let ack = self
            .rx
            .request(json!({"op":"receipt","status":"read","message_id":push.value["message_id"]}))
            .await;
        assert_eq!(ack["ok"], true, "{ack}");
    }

    async fn reached(&self, expected: &Standing, mid: &str) -> Standing {
        expected
            .reached(&self.f, &self.sender_cfg, &self.recv_cfg, mid)
            .await
    }

    /// The read receipt the sender's session is pushed for `mid`.
    async fn told_read(&mut self, mid: &str) -> Value {
        self.tx
            .until("the read receipt of its message", |v| {
                v["type"] == "receipt" && v["message_id"] == mid && v["status"] == "read"
            })
            .await
    }

    async fn stop(self) {
        self.recipient.shutdown().await;
        self.sender.shutdown().await;
        std::fs::remove_dir(self.recv_cfg.sock.parent().unwrap()).unwrap();
        std::fs::remove_dir(self.sender_cfg.sock.parent().unwrap()).unwrap();
        self.f.stop().await;
    }
}

/// A session can report a message read before the write that handed it the
/// message is known to be done. The read receipt is then the only receipt the
/// recipient sends, and the relay has to take it for a message it has only
/// dispatched.
#[tokio::test]
async fn a_read_reported_before_the_write_is_done_reaches_the_relay_and_the_sender() {
    let mut pair = Pair::start().await;
    let (mid, push) = pair.send().await;
    pair.read(&push).await;
    // The write is still not done: no delivered receipt exists anywhere.
    let read = Standing::read();
    assert_eq!(pair.reached(&read, &mid).await, read);
    assert_eq!(pair.told_read(&mid).await["from"], TARGET);
    push.written.unwrap().send(Ok(())).unwrap();
    pair.stop().await;
}

/// The delivery is confirmed only after the read is settled everywhere: the
/// write is done then, and a delivered receipt reaches the relay after it.
/// Neither lowers what the read receipt established, and neither is sent
/// again.
#[tokio::test]
async fn a_delivery_confirmed_after_the_read_lowers_nothing_and_is_not_repeated() {
    let mut pair = Pair::start().await;
    let (mid, push) = pair.send().await;
    pair.read(&push).await;
    let read = Standing::read();
    assert_eq!(pair.reached(&read, &mid).await, read);
    assert_eq!(pair.told_read(&mid).await["from"], TARGET);

    push.written.unwrap().send(Ok(())).unwrap();
    let (key, path, boundary) = ledger(&pair.recv_cfg)
        .query_row(
            "SELECT root, origin, path, boundary FROM ingress WHERE id=?1",
            [&mid],
            |r| {
                let key = Key {
                    root: r.get(0)?,
                    origin: r.get(1)?,
                    id: mid.clone(),
                };
                Ok((key, r.get::<_, String>(2)?, r.get::<_, i64>(3)?))
            },
        )
        .unwrap();
    let path: PathTaken = serde_json::from_str(&path).unwrap();
    queue_receipt(
        &pair.recipient.runtime,
        &key,
        TARGET,
        &path,
        boundary as u64,
        "delivered",
    );
    assert_eq!(attempts(&pair.recv_cfg, &mid, "delivered"), Some(0));
    // The relay answers it with a refusal: its proof is not kept.
    sent(&pair.recv_cfg, &mid, "delivered").await;
    assert_eq!(pair.reached(&read, &mid).await, read);
    // Nothing is sent, delivered or reported a second time.
    let (receipt, copy) = tokio::join!(
        tokio::time::timeout(
            QUIET,
            pair.tx.until("a second receipt", |v| {
                v["type"] == "receipt" && v["message_id"] == mid.as_str()
            }),
        ),
        tokio::time::timeout(QUIET, pair.writes.recv()),
    );
    assert!(receipt.is_err(), "the sender's session was told twice");
    assert!(copy.is_err(), "the recipient's session was pushed a copy");
    assert_eq!(pair.reached(&read, &mid).await, read);
    let dispatched: i64 = Database::open(&pair.f.db)
        .unwrap()
        .query_row(
            "SELECT attempts FROM messages WHERE message_id=?1",
            [&mid],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(dispatched, 1, "the relay dispatched the message again");
    pair.stop().await;
}

/// The delivered receipt meets a relay failure and waits out its retry delay.
/// The read receipt is queued meanwhile and is due at once, so it reaches the
/// relay first, and the delivered receipt after it.
#[tokio::test]
async fn a_read_sent_while_delivered_waits_for_its_retry_is_what_relay_and_sender_keep() {
    let mut fixture = Fixture::start().await;
    let (a, am) = add_member(&mut fixture, "retry-sender");
    let (b, bm) = add_member(&mut fixture, "retry-recipient");
    let root = fixture.mesh.authority.root_spki().to_vec();
    let route = format!("{TARGET}@{}", identity::fingerprint(b.device.spki()));
    let (tx_mgr, mut tx_plugin) = manager(&fixture.temp.0.join("tx"), SOURCE);
    let (rx_mgr, mut rx_plugin) = manager(&fixture.temp.0.join("rx"), TARGET);
    let peer = |device, credential| {
        Arc::new(Peer {
            addr: fixture.addr,
            pin: fixture.pin,
            root: root.clone(),
            device: Arc::new(device),
            credential,
            fixture_key: FIXTURE_KEY,
            ohttp: None,
            proxy: false,
        })
    };
    let recipient = peer(b.device, bm.as_bytes().to_vec());
    let origin = peer(a.device, am.as_bytes().to_vec());
    let receiver = attach(&rx_mgr, recipient.clone()).await.unwrap();
    let sender = attach(&tx_mgr, origin.clone()).await.unwrap();
    sender.refresh().await.unwrap();
    let accepted = tx_mgr
        .send(SOURCE, &route, "body", "", "bypass")
        .await
        .unwrap();
    assert_eq!(accepted["authority"], "relay", "{accepted}");
    let mid = str_field(&accepted, "message_id").to_owned();
    let push = next(&mut rx_plugin).await;
    let local_id = str_field(&push.value, "message_id").to_owned();
    // Only the recipient's link talks to the relay from here on, so the
    // request the relay leaves unanswered below is one of the recipient's.
    sender.stop().await;

    // The relay drops the connection instead of answering the delivered
    // receipt. A link sends one request at a time and counts an attempt
    // before it sends a receipt, so the count tells that receipt from the
    // link's periodic listing, which is let through.
    let mut written = push.written;
    loop {
        let (arrived, release) = fixture.request_gate.arm();
        if let Some(written) = written.take() {
            written.send(Ok(())).unwrap();
        }
        tokio::time::timeout(LIMIT, arrived)
            .await
            .expect("the recipient's link sent the relay nothing")
            .unwrap();
        let receipt = attempts(&rx_mgr.cfg, &mid, "delivered") == Some(1);
        release.send(!receipt).unwrap();
        if receipt {
            break;
        }
    }
    receiver.stop().await;
    // The receipt keeps its place. The recipient's clock stands still, so
    // its retry is not due.
    assert_eq!(attempts(&rx_mgr.cfg, &mid, "delivered"), Some(1));
    assert_eq!(status(&fixture, &mid).as_deref(), Some("accepted"));

    rx_mgr.local_receipt(&local_id, TARGET, "read").await;
    let receiver = attach(&rx_mgr, recipient).await.unwrap();
    sent(&rx_mgr.cfg, &mid, "read").await;
    assert_eq!(
        attempts(&rx_mgr.cfg, &mid, "delivered"),
        Some(1),
        "the delivered receipt was sent before its retry was due"
    );
    rx_mgr.clock.manual().unwrap().advance(200);
    sent(&rx_mgr.cfg, &mid, "delivered").await;

    let sender = attach(&tx_mgr, origin).await.unwrap();
    let read = Standing::read();
    assert_eq!(
        read.reached(&fixture, &tx_mgr.cfg, &rx_mgr.cfg, &mid).await,
        read
    );
    let told = next(&mut tx_plugin).await;
    assert_eq!(
        (&told.value["type"], &told.value["status"]),
        (&json!("receipt"), &json!("read")),
        "{}",
        told.value
    );
    assert_eq!(told.value["message_id"], mid.as_str());
    told.written.unwrap().send(Ok(())).unwrap();
    receiver.stop().await;
    sender.stop().await;
    fixture.stop().await;
}
