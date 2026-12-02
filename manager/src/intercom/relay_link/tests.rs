use super::*;
use crate::{
    clock::Clock,
    intercom::{
        config::Config, engine, mesh::transport::handle_mesh_send, Push as LocalPush, Session,
    },
    relay::{
        submission::Submission,
        tests::{delivery_wire::add_member, Fixture, NOW},
    },
};
use std::path::Path;

#[cfg(unix)]
mod production;

const TARGET: &str = "pi/target";
const SOURCE: &str = "pi/sender";
const FIXTURE_KEY: [u8; 32] = [13; 32];

fn manager(dir: &Path, session: &str) -> (Shared, mpsc::Receiver<LocalPush>) {
    std::fs::create_dir_all(dir.join("mesh")).unwrap();
    let clock = Clock::manual_for_test();
    clock.resume_at(NOW);
    let rt = engine::transport_runtime_on(
        Config {
            state_dir: dir.into(),
            ..Config::default()
        },
        clock,
    );
    let (tx, rx) = mpsc::channel(8);
    rt.state.lock().unwrap().sessions.insert(
        session.into(),
        Session {
            value: json!({"id":session,"name":"local field","harness":"pi"}),
            owner: 1,
            epoch: 1,
            tx,
            disconnect: None,
            caps: Default::default(),
            idle_since: None,
        },
    );
    (rt, rx)
}

fn install_mesh(
    rt: &Shared,
    spki: &[u8],
    root: &[u8],
    label: &str,
    target: &str,
) -> (LinkId, mpsc::Receiver<LocalPush>) {
    let peer = identity::mesh_id(spki);
    let id = LinkId::Mesh(peer);
    let (tx, rx) = mpsc::channel(8);
    let mut state = rt.state.lock().unwrap();
    state.mesh.force_up(peer, id);
    let l = state.links.insert(id);
    l.mesh_label = label.into();
    l.mesh_raw_name = label.into();
    l.mesh_fingerprint = identity::fingerprint(spki);
    l.connection.mesh_root = identity::fingerprint(root);
    l.connection.generation = 1;
    l.connection.writer = Some(tx);
    l.connection.directory =
        vec![json!({"id":target,"machine_id":label,"name":"direct field","harness":"pi"})];
    (id, rx)
}

async fn next(rx: &mut mpsc::Receiver<LocalPush>) -> LocalPush {
    tokio::time::timeout(BUDGET, rx.recv())
        .await
        .unwrap()
        .unwrap()
}

fn ack(rt: &Runtime, id: LinkId, reply: Value) {
    let rpc = str_field(&reply, "id");
    rt.state
        .lock()
        .unwrap()
        .links
        .get_mut(id)
        .connection
        .take_pending(1, rpc)
        .unwrap()
        .send(reply)
        .unwrap();
}

fn fence(rt: &Runtime, id: LinkId, possible_write: Option<&str>) {
    let mut state = rt.state.lock().unwrap();
    let l = &mut state.links.get_mut(id).connection;
    if let Some(rpc) = possible_write {
        l.written.insert((1, rpc.into()));
    }
    l.writer = None;
    l.settle_generation(1);
}

fn status(f: &Fixture, mid: &str) -> Option<String> {
    use rusqlite::OptionalExtension as _;
    rusqlite::Connection::open(&f.db)
        .unwrap()
        .query_row(
            "SELECT status FROM messages WHERE message_id=?1",
            [mid],
            |r| r.get(0),
        )
        .optional()
        .unwrap()
}

async fn wait_status(f: &Fixture, mid: &str, expected: &str) {
    tokio::time::timeout(BUDGET, async {
        while status(f, mid).as_deref() != Some(expected) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn o10_direct_wins_and_only_fenced_prewrite_loss_falls_back() {
    let mut fixture = Fixture::start().await;
    let (a, am) = add_member(&mut fixture, "o10-sender");
    let (b, bm) = add_member(&mut fixture, "o10-recipient");
    let root = fixture.mesh.authority.root_spki().to_vec();
    let (tx_mgr, _tx_plugin) = manager(&fixture.temp.0.join("tx"), SOURCE);
    let (rx_mgr, mut rx_plugin) = manager(&fixture.temp.0.join("rx"), TARGET);
    let (a_link, mut a_writer) = install_mesh(&tx_mgr, b.device.spki(), &root, "target", TARGET);
    let (b_link, mut b_writer) = install_mesh(&rx_mgr, a.device.spki(), &root, "sender", SOURCE);
    let peer = |device, credential| {
        Arc::new(Peer {
            addr: fixture.addr,
            pin: fixture.pin,
            root: root.clone(),
            device: Arc::new(device),
            credential,
            fixture_key: FIXTURE_KEY,
        })
    };
    let recipient = peer(b.device, bm.as_bytes().to_vec());
    let receiver = attach(&rx_mgr, recipient.clone()).await.unwrap();
    let sender = attach(&tx_mgr, peer(a.device, am.as_bytes().to_vec()))
        .await
        .unwrap();
    sender.refresh().await.unwrap();
    let target_rows = tx_mgr
        .directory()
        .await
        .into_iter()
        .filter(|r| r["id"] == TARGET)
        .collect::<Vec<_>>();
    assert_eq!(target_rows.len(), 1);
    assert_eq!(target_rows[0]["name"], "direct field");
    let lanes = engine::delivery_lanes(&rx_mgr);

    let send = |rt: Shared, body: &'static str| {
        tokio::spawn(async move { rt.send(SOURCE, TARGET, body, "", "bypass").await.unwrap() })
    };
    let sent = send(tx_mgr.clone(), "direct body");
    let p = next(&mut a_writer).await.value;
    let mid = str_field(&p, "message_id");
    let mut ack_gate = None;
    ack(
        &tx_mgr,
        a_link,
        handle_mesh_send(&rx_mgr, b_link, 1, &p, &lanes, &mut ack_gate).await,
    );
    assert!(ack_gate.is_none());
    assert_eq!(sent.await.unwrap()["status"], "accepted");
    let local = next(&mut rx_plugin).await;
    assert_eq!(local.value["body"], "direct body");
    local.written.unwrap().send(Ok(())).unwrap();
    let receipt = next(&mut b_writer).await.value;
    assert_eq!(receipt["message_id"], mid);
    assert_eq!(receipt["status"], "delivered");
    assert_eq!(status(&fixture, mid), None);

    let sent = send(tx_mgr.clone(), "ACK lost");
    let p = next(&mut a_writer).await.value;
    tx_mgr.clock.manual().unwrap().advance(15_000);
    assert_eq!(
        tokio::time::timeout(BUDGET, sent).await.unwrap().unwrap()["status"],
        "unknown"
    );
    assert_eq!(status(&fixture, str_field(&p, "message_id")), None);

    let sent = send(tx_mgr.clone(), "possibly written");
    let p = next(&mut a_writer).await.value;
    fence(&tx_mgr, a_link, Some(str_field(&p, "id")));
    assert_eq!(sent.await.unwrap()["status"], "unknown");
    assert_eq!(status(&fixture, str_field(&p, "message_id")), None);

    // Same prepared direct packet sat behind a fenced writer's inlet. No
    // writer mark reached the socket queue, so the relay may carry it once.
    let (writer, mut inbox) = mpsc::channel(8);
    tx_mgr
        .state
        .lock()
        .unwrap()
        .links
        .get_mut(a_link)
        .connection
        .writer = Some(writer);
    let sent = send(tx_mgr.clone(), "fenced body");
    tokio::time::timeout(BUDGET, async {
        while inbox.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    fence(&tx_mgr, a_link, None);
    let p = inbox.try_recv().unwrap().value;
    let mid = str_field(&p, "message_id");
    assert_eq!(sent.await.unwrap()["message_id"], mid);
    let local = next(&mut rx_plugin).await;
    assert_eq!(local.value["body"], "fenced body");
    let local_id = str_field(&local.value, "message_id").to_owned();
    local.written.unwrap().send(Ok(())).unwrap();
    wait_status(&fixture, mid, "delivered").await;
    receiver.stop().await;
    rx_mgr.local_receipt(&local_id, TARGET, "read").await;
    // The original ingress was relay; read is durable even when that relay
    // generation is gone, and must not pick the available direct writer.
    assert!(b_writer.try_recv().is_err());
    assert_eq!(status(&fixture, mid).as_deref(), Some("delivered"));
    // Reopen manager storage, not just the WebSocket. The read is retried
    // only by the same pinned relay identity.
    rx_mgr.state.lock().unwrap().incoming.replay.ledger.take();
    let receiver = attach(&rx_mgr, recipient).await.unwrap();
    wait_status(&fixture, mid, "read").await;
    receiver.stop().await;
    sender.stop().await;
    fixture.stop().await;
}

#[tokio::test(start_paused = true)]
async fn o10_racing_copies_use_one_injection_and_their_own_receipts() {
    use crate::relay::{tests::TempDir, wire::Deliver};

    // Regression: exercise both real ingress paths below the socket. TLS and
    // relay RPC deadlines are unrelated to the reservation/receipt interleaving.
    // The adjacent O10 fallback test still exercises pinned relay transport.
    let dir = TempDir::new();
    let valid_for = 100_000;
    let mut origin =
        identity::RootAuthority::init(&dir.0.join("origin"), "sender", NOW, valid_for).unwrap();
    let invite = origin
        .authority
        .create_invite(NOW, valid_for, vec![])
        .unwrap();
    let recipient = identity::join_local(
        &dir.0.join("recipient"),
        invite.expose_secret(),
        "recipient",
        NOW,
    )
    .unwrap();
    let credential = origin
        .authority
        .admit_first(
            recipient.credential.as_bytes(),
            recipient.device.spki(),
            NOW,
            valid_for,
        )
        .unwrap();
    let root = origin.authority.root_spki();
    let (rx_mgr, mut plugin) = manager(&dir.0.join("race-rx"), TARGET);
    let (b_link, mut direct) = install_mesh(&rx_mgr, origin.device.spki(), root, "sender", SOURCE);
    let (commands, _inbox) = mpsc::channel(8);
    let handle = Handle {
        config: Arc::new(LinkConfig {
            root: root.to_vec(),
            device: Arc::new(recipient.device),
            credential: credential.as_bytes().to_vec(),
        }),
        crypto: Crypto::Fixture(FIXTURE_KEY),
        directory: Arc::new(Mutex::new(
            Directory::open(root, &rx_mgr.cfg.state_dir.join("mesh"), Vec::new()).unwrap(),
        )),
        identity_stamp: identity::mesh_stamp(&rx_mgr.cfg.state_dir),
        scope: "pinned-relay".into(),
        generation: 1,
        commands,
    };
    let lanes = engine::delivery_lanes(&rx_mgr);
    let body = "race body";
    let direct_frame = |mid| {
        json!({"type":"send","id":"rpc","to":TARGET,"body":body,"message_id":mid,
               "from_mode":"bypass","created_at_ms":NOW,"expires_at_ms":NOW+5000})
    };
    let relay_copy = |mid: &str| {
        let routing = Routing {
            message_id: mid.into(),
            expected_recipient_device_id: identity::fingerprint(handle.config.device.spki()),
            to_session: TARGET.into(),
            from_session: None,
            reply_to: None,
            from_mode: "bypass".into(),
            created_at_ms: NOW,
            expires_at_ms: NOW + 5000,
        };
        let submission = Submission::sign(
            root,
            &origin.device,
            origin.credential.as_bytes(),
            routing.clone(),
            &fixture_seal(&FIXTURE_KEY, body.as_bytes()).unwrap(),
        )
        .unwrap();
        let deliver = Deliver {
            origin_device_id: identity::fingerprint(origin.device.spki()),
            member: submission.member,
            dispatch_deadline_ms: routing.expires_at_ms,
            routing,
            opaque: submission.opaque,
        };
        validate_fixture(&rx_mgr, &handle, &FIXTURE_KEY, deliver).unwrap()
    };

    let receipts = || {
        rx_mgr
            .with_ingress(|ledger| ledger.receipts(&handle.scope, NOW))
            .unwrap()
            .unwrap()
    };
    let mid = "race-mid";
    let mut ack_gate = None;
    assert_eq!(
        handle_mesh_send(&rx_mgr, b_link, 1, &direct_frame(mid), &lanes, &mut ack_gate).await["status"],
        "accepted"
    );
    assert!(ack_gate.is_none());
    let local = next(&mut plugin).await;
    assert_eq!(local.value["body"], body);
    let local_id = str_field(&local.value, "message_id").to_owned();
    let (verified, label, frame) = relay_copy(mid);
    let path = verified.path.clone();
    let mut duplicate = std::pin::pin!(rx_mgr.inject_replay(verified, &label, &frame));
    assert!(
        futures_util::poll!(&mut duplicate).is_pending(),
        "relay copy must wait while the direct write is unsettled"
    );
    assert!(plugin.try_recv().is_err());
    assert!(direct.try_recv().is_err());
    assert!(receipts().is_empty());

    local.written.unwrap().send(Ok(())).unwrap();
    duplicate.await;
    let delivered = next(&mut direct).await.value;
    assert_eq!(delivered["message_id"], mid);
    assert_eq!(delivered["status"], "delivered");
    assert!(plugin.try_recv().is_err());
    rx_mgr.local_receipt(&local_id, TARGET, "read").await;
    let read = next(&mut direct).await.value;
    assert_eq!(read["message_id"], mid);
    assert_eq!(read["status"], "read");
    let outbox = receipts();
    assert_eq!(
        outbox.len(),
        1,
        "direct read must not advance the relay receipt"
    );
    assert_eq!(outbox[0].route.0.id, mid);
    assert_eq!(outbox[0].route.1, TARGET);
    assert_eq!(outbox[0].route.2, path);
    assert_eq!(outbox[0].status, "delivered");

    // Flip the winner: reserve from the relay first, then race a direct copy.
    let mid = "relay-first";
    let (verified, label, frame) = relay_copy(mid);
    let path = verified.path.clone();
    let mut first = std::pin::pin!(rx_mgr.inject_replay(verified.clone(), &label, &frame));
    assert!(futures_util::poll!(&mut first).is_pending());
    let local = next(&mut plugin).await;
    assert_eq!(local.value["body"], body);
    let mut ack_gate = None;
    assert_eq!(
        handle_mesh_send(&rx_mgr, b_link, 1, &direct_frame(mid), &lanes, &mut ack_gate).await["status"],
        "accepted"
    );
    assert!(ack_gate.is_none());
    local.written.unwrap().send(Ok(())).unwrap();
    first.await;
    let delivered = next(&mut direct).await.value;
    assert_eq!(delivered["message_id"], mid);
    assert_eq!(delivered["status"], "delivered");
    assert!(plugin.try_recv().is_err());
    let outbox = receipts();
    assert_eq!(outbox.len(), 2);
    let got = outbox
        .iter()
        .find(|receipt| receipt.route.0.id == mid)
        .unwrap();
    assert_eq!(got.route.2, path);
    assert_eq!(got.status, "delivered");

    // Acknowledge the pending relay receipt, then reopen and replay the same
    // envelope. The result must be re-enqueued on its original relay route.
    rx_mgr
        .with_ingress(|ledger| ledger.ack(&handle.scope, got))
        .unwrap()
        .unwrap();
    rx_mgr.state.lock().unwrap().incoming.replay.ledger.take();
    rx_mgr.inject_replay(verified, &label, &frame).await;
    assert!(
        plugin.try_recv().is_err(),
        "reopened ledger allowed relay replay"
    );
    assert!(
        direct.try_recv().is_err(),
        "relay replay emitted a direct receipt"
    );
    let outbox = receipts();
    assert_eq!(outbox.len(), 2);
    let got = outbox
        .iter()
        .find(|receipt| receipt.route.0.id == mid)
        .unwrap();
    assert_eq!(got.route.2, path);
    assert_eq!(got.status, "delivered");
}
