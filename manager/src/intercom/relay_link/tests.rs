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
    manager_at(dir, session, NOW)
}

fn manager_at(dir: &Path, session: &str, now: u64) -> (Shared, mpsc::Receiver<LocalPush>) {
    std::fs::create_dir_all(dir.join("mesh")).unwrap();
    let clock = Clock::manual_for_test();
    clock.resume_at(now);
    let rt = engine::transport_runtime_on(
        Config {
            state_dir: dir.into(),
            ..Config::default()
        },
        clock,
    );
    let rx = add_session(&rt, session);
    (rt, rx)
}

fn add_session(rt: &Shared, session: &str) -> mpsc::Receiver<LocalPush> {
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
    rx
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

fn relay_delivery(mid: &str) -> crate::relay::wire::Deliver {
    crate::relay::wire::Deliver {
        origin_device_id: "origin".into(),
        member: String::new(),
        opaque: String::new(),
        routing: Routing {
            message_id: mid.into(),
            expected_recipient_device_id: "recipient".into(),
            to_session: TARGET.into(),
            from_session: Some(SOURCE.into()),
            reply_to: Some(SOURCE.into()),
            from_mode: "prompting".into(),
            created_at_ms: NOW,
            expires_at_ms: NOW + 1000,
        },
        dispatch_deadline_ms: NOW + 1000,
    }
}

#[test]
fn relay_lane_full_requests_connection_teardown() {
    let lanes = crate::intercom::delivery::Lanes::new(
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
    assert!(enqueue_relay_delivery(&lanes, relay_delivery("lane-full"), Slot::default()).is_err());
}

#[test]
fn relay_delivery_failure_requests_connection_teardown() {
    assert!(relay_delivery_failed(Some(())).is_err());
}

#[tokio::test]
async fn relay_capacity_requests_connection_teardown_to_release_the_claim() {
    let dir = crate::relay::tests::TempDir::new();
    let (rt, _plugin) = manager(&dir.0, TARGET);
    rt.with_ingress(|db| db.floor(NOW)).unwrap().unwrap();
    let db = rusqlite::Connection::open(dir.0.join("mesh/device-ingress.sqlite3")).unwrap();
    db.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<4096)
         INSERT INTO ingress
         SELECT 'root','origin','capacity-'||i,'pi/other',zeroblob(32),?1,?2,?3,
                '{\"Direct\":{\"generation\":1,\"epoch\":\"test\"}}',
                'remote-'||i,1 FROM n",
        rusqlite::params![NOW as i64, (NOW + 1_000) as i64, (NOW + 301_000) as i64],
    )
    .unwrap();
    let verified = replay::Verified {
        key: Key {
            root: "root".into(),
            origin: "origin".into(),
            id: "capacity-overflow".into(),
        },
        path: PathTaken::Relay {
            scope: "relay".into(),
            generation: 1,
            recipient: "recipient".into(),
            commitment: [7; 32],
        },
        lifetime: Lifetime {
            created_at_ms: NOW,
            expires_at_ms: NOW + 1_000,
        },
    };
    let frame = json!({
        "session_id": TARGET,
        "from": SOURCE,
        "reply_to": SOURCE,
        "from_mode": "prompting",
        "body": "capacity",
    });
    assert_eq!(
        rt.inject_replay(verified, "machine", &frame).await,
        replay::InjectionOutcome::RetryableNoWrite,
    );
}

#[tokio::test]
async fn relay_post_drain_waits_for_an_in_flight_side_effect() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    let finished = Arc::new(AtomicBool::new(false));
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let mut posts = tokio::task::JoinSet::new();
    let task_finished = finished.clone();
    posts.spawn(async move {
        let _ = started_tx.send(());
        let _ = release_rx.await;
        task_finished.store(true, Ordering::SeqCst);
    });
    started_rx.await.unwrap();
    let mut drain = tokio::spawn(async move { drain_posts(&mut posts).await });
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut drain)
            .await
            .is_err(),
        "post drain aborted the in-flight side effect"
    );
    release_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(1), drain)
        .await
        .unwrap()
        .unwrap();
    assert!(finished.load(Ordering::SeqCst));
}

async fn next(rx: &mut mpsc::Receiver<LocalPush>) -> LocalPush {
    tokio::time::timeout(BUDGET, rx.recv())
        .await
        .unwrap()
        .unwrap()
}

/// Waits until `done`, for as long as the receipts counted by `receipts` keep
/// coming: a link sends the receipts for what was confirmed one after another,
/// each with durable writes, before it takes its next delivery or command. How
/// long that takes depends on the machine, so the limit is the budget of one
/// request for each receipt, not one for all of them.
async fn while_receipts_flow(receipts: impl Fn() -> usize, done: impl std::future::Future) {
    tokio::pin!(done);
    let mut seen = receipts();
    while tokio::time::timeout(BUDGET, &mut done).await.is_err() {
        let now = receipts();
        assert!(now > seen, "neither done nor one more receipt in time");
        seen = now;
    }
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
async fn closed_direct_inlet_is_immediate_no_write() {
    let dir = crate::relay::tests::TempDir::new();
    let (rt, _plugin) = manager(&dir.0, SOURCE);
    let root = [7; 32];
    let (link, inlet) = install_mesh(&rt, &[8; 32], &root, "peer", TARGET);
    drop(inlet);
    let result = link_rpc::device_attempt(
        &rt,
        link,
        &identity::fingerprint(&root),
        Some(1),
        json!({"type":"send","message_id":"closed","to":TARGET,"body":"body"}),
    )
    .await;
    assert!(matches!(result, DirectAttempt::NoWrite));
}

#[tokio::test]
async fn direct_mesh_missing_lifetime_never_reaches_m1_dedup() {
    let dir = crate::relay::tests::TempDir::new();
    let (rt, mut plugin) = manager(&dir.0, TARGET);
    let root = [9; 32];
    let (link, mut receipts) = install_mesh(&rt, &[10; 32], &root, "peer", SOURCE);
    let lanes = engine::delivery_lanes(&rt);
    rt.state
        .lock()
        .unwrap()
        .remember_injection("missing-lifetime", TARGET, None);
    let mut gate = None;
    let frames = [
        json!({"type":"send","id":"missing-both","message_id":"missing-lifetime","to":TARGET,
            "reply_to":SOURCE,"body":"original"}),
        json!({"type":"send","id":"missing-expiry","message_id":"missing-lifetime","to":TARGET,
            "reply_to":SOURCE,"body":"original","created_at_ms":NOW}),
        json!({"type":"send","id":"missing-created","message_id":"missing-lifetime","to":TARGET,
            "reply_to":SOURCE,"body":"original","expires_at_ms":NOW+1000}),
        json!({"type":"send","id":"conflict","message_id":"missing-lifetime","to":TARGET,
            "reply_to":SOURCE,"body":"conflicting replay"}),
    ];
    for frame in frames {
        let response = handle_mesh_send(&rt, link, 1, &frame, &lanes, &mut gate).await;
        assert_eq!(response["code"], "protocol", "{response}");
        assert!(gate.is_none());
    }
    assert!(plugin.try_recv().is_err(), "missing lifetime reached the local writer");
    assert!(receipts.try_recv().is_err(), "missing lifetime reached M1 receipt handling");
    lanes.shutdown().await;
}

#[tokio::test]
async fn direct_rejects_unknown_target_before_accepting() {
    let dir = crate::relay::tests::TempDir::new();
    let (rt, _plugin) = manager(&dir.0, SOURCE);
    let root = [9; 32];
    let (link, _writer) = install_mesh(&rt, &[10; 32], &root, "peer", "pi/missing");
    let lanes = engine::delivery_lanes(&rt);
    let mut gate = None;
    let response = handle_mesh_send(
        &rt,
        link,
        1,
        &json!({"type":"send","id":"rpc","message_id":"missing","to":"pi/missing",
            "body":"body","created_at_ms":NOW,"expires_at_ms":NOW+1000}),
        &lanes,
        &mut gate,
    )
    .await;
    assert_eq!(response["code"], "unknown_session", "{response}");
    lanes.shutdown().await;
}

#[tokio::test]
async fn disappearing_direct_target_gets_terminal_receipt() {
    let dir = crate::relay::tests::TempDir::new();
    let (rt, _plugin) = manager(&dir.0, TARGET);
    let root = [11; 32];
    let (link, mut writer) = install_mesh(&rt, &[12; 32], &root, "peer", TARGET);
    let run_rt = rt.clone();
    let lanes = super::super::delivery::Lanes::new(
        super::super::delivery::LaneCaps {
            workers: 0,
            per_key: 8,
            keys: 8,
            budget: 1024 * 1024,
            max_items: 8,
        },
        |_| 1,
        Arc::new(move |delivery: super::super::delivery::MeshDelivery| {
            let rt = run_rt.clone();
            Box::pin(async move {
                rt.inject_replay(
                    delivery.replay.unwrap(),
                    &delivery.peer_label,
                    &delivery.frame,
                )
                .await;
            })
        }),
        Arc::new(|_| {}),
    );
    let response = replay::direct(
        &rt,
        link,
        1,
        &json!({"type":"send","id":"rpc","message_id":"vanished","to":TARGET,
            "body":"body","created_at_ms":NOW,"expires_at_ms":NOW+1000}),
        &lanes,
    )
    .await;
    assert_eq!(response["status"], "accepted", "{response}");
    rt.state.lock().unwrap().sessions.remove(TARGET);
    lanes.add_worker_permit();
    let receipt = next(&mut writer).await.value;
    assert_eq!(receipt["message_id"], "vanished");
    assert_eq!(receipt["status"], "dropped");
    lanes.shutdown().await;
}

#[tokio::test]
async fn failed_replay_finish_is_not_retried_by_guard_drop() {
    let dir = crate::relay::tests::TempDir::new();
    let (rt, mut plugin) = manager(&dir.0, TARGET);
    let root = [13; 32];
    let (link, mut writer) = install_mesh(&rt, &[14; 32], &root, "peer", TARGET);
    let lanes = engine::delivery_lanes(&rt);
    rt.with_ingress(|ledger| ledger.fail_next_finish()).unwrap();

    let response = replay::direct(
        &rt,
        link,
        1,
        &json!({"type":"send","id":"rpc","message_id":"finish-once","to":TARGET,
            "body":"body","created_at_ms":NOW,"expires_at_ms":NOW+1000}),
        &lanes,
    )
    .await;
    assert_eq!(response["status"], "accepted", "{response}");
    next(&mut plugin)
        .await
        .written
        .unwrap()
        .send(Ok(()))
        .unwrap();
    let receipt = next(&mut writer).await.value;
    assert_eq!(receipt["status"], "unknown", "{receipt}");
    lanes.shutdown().await;

    let state: i64 = rusqlite::Connection::open(dir.0.join("mesh/device-ingress.sqlite3"))
        .unwrap()
        .query_row(
            "SELECT state FROM ingress WHERE id='finish-once'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        state, 0,
        "Guard::drop retried the failed finish and settled the row"
    );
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
            ohttp: None,
            proxy: false,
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
    let scope = receiver.handle.scope.clone();
    let gone = Key {
        root: identity::fingerprint(&receiver.handle.config.root),
        origin: identity::fingerprint(sender.handle.config.device.spki()),
        id: rpc_id(),
    };
    let path = PathTaken::Relay {
        scope: scope.clone(),
        generation: receiver.handle.generation,
        recipient: identity::fingerprint(receiver.handle.config.device.spki()),
        commitment: [0; 32],
    };
    queue_receipt(&rx_mgr, &gone, TARGET, &path, NOW + 15_001, "delivered");
    let db = rusqlite::Connection::open(rx_mgr.cfg.state_dir.join("mesh/device-ingress.sqlite3")).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let present: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM receipt_outbox WHERE id=?1)",
                [&gone.id], |r| r.get(0)).unwrap();
            if !present {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }).await.expect("terminal relay error did not remove the receipt");
    receiver.stop().await;
    rx_mgr.local_receipt(&local_id, TARGET, "read").await;
    // The original ingress was relay; read is durable even when that relay
    // generation is gone, and must not pick the available direct writer.
    assert!(b_writer.try_recv().is_err());
    assert_eq!(status(&fixture, mid).as_deref(), Some("delivered"));
    // Reopen manager storage, not just the WebSocket. The read is retried
    // only by the same pinned relay identity.
    rx_mgr.persistence.ledger.lock().unwrap().take();
    let receiver = attach(&rx_mgr, recipient).await.unwrap();
    wait_status(&fixture, mid, "read").await;
    receiver.stop().await;
    sender.stop().await;
    fixture.stop().await;
}

/// The network report says how each remote session is reached: over the
/// mesh wherever a link carries it, and through the relay only when the
/// relay's listing is all that knows the session.
#[tokio::test]
async fn network_status_reports_a_relay_only_session_as_relay_and_a_mesh_linked_one_as_mesh() {
    let mut fixture = Fixture::start().await;
    let (here, here_member) = add_member(&mut fixture, "via-here");
    let (both, both_member) = add_member(&mut fixture, "via-both");
    let (far, far_member) = add_member(&mut fixture, "via-far");
    let root = fixture.mesh.authority.root_spki().to_vec();
    let far_device = identity::fingerprint(far.device.spki());
    let (local, _local_plugin) = manager(&fixture.temp.0.join("here"), SOURCE);
    let (both_mgr, _both_plugin) = manager(&fixture.temp.0.join("both"), "pi/both");
    let (far_mgr, _far_plugin) = manager(&fixture.temp.0.join("far"), "pi/relayed");
    // This machine is linked to `both`, which is on the relay too, and to
    // `direct`, which the relay has never seen. `far` is on the relay only.
    let (_both_link, _both_writer) =
        install_mesh(&local, both.device.spki(), &root, "both", "pi/both");
    let (_direct_link, _direct_writer) = install_mesh(&local, &[21; 32], &root, "direct", "pi/direct");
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
    let both_relay = attach(&both_mgr, peer(both.device, both_member.as_bytes().to_vec()))
        .await
        .unwrap();
    let far_relay = attach(&far_mgr, peer(far.device, far_member.as_bytes().to_vec()))
        .await
        .unwrap();
    let local_relay = attach(&local, peer(here.device, here_member.as_bytes().to_vec()))
        .await
        .unwrap();
    local_relay.refresh().await.unwrap();

    let network = local.network_status().await;
    let mut reached: Vec<(&str, &str, &str)> = network
        .remote_sessions
        .iter()
        .map(|session| (session.id.as_str(), session.machine_id.as_str(), session.via.as_str()))
        .collect();
    reached.sort();
    assert_eq!(
        reached,
        [
            // Listed by the relay as well: the link is how it is reached.
            ("pi/both", "both", "mesh"),
            ("pi/direct", "direct", "mesh"),
            ("pi/relayed", far_device.as_str(), "relay"),
        ]
    );
    // The directory rows themselves say nothing about the route.
    assert!(local.directory().await.iter().all(|row| row.get("via_relay").is_none()));

    local_relay.stop().await;
    far_relay.stop().await;
    both_relay.stop().await;
    fixture.stop().await;
}

#[tokio::test]
async fn direct_only_mesh_without_durable_ingress_uses_m1_dedup_and_reports_error() {
    let tmp = crate::relay::tests::TempDir::new();
    let (rt, mut plugin) = manager(&tmp.0, TARGET);
    let ledger_owner = crate::intercom::ingress::Ledger::open(&tmp.0.join("mesh")).unwrap();
    let sender = identity::RootAuthority::init(&tmp.0.join("peer"), "peer", NOW, 100_000).unwrap();
    let (link, mut receipts) = install_mesh(&rt, sender.device.spki(), sender.authority.root_spki(), "peer", SOURCE);
    let lanes = engine::delivery_lanes(&rt);
    let frame = json!({"type":"send","to":TARGET,"reply_to":SOURCE,"body":"direct only",
        "message_id":"direct-only-retry","created_at_ms":NOW,"expires_at_ms":NOW+5000});
    let mut gate = None;
    assert_eq!(handle_mesh_send(&rt, link, 1, &frame, &lanes, &mut gate).await["status"], "accepted");
    let push = next(&mut plugin).await;
    assert_eq!(push.value["body"], "direct only");
    push.written.unwrap().send(Ok(())).unwrap();
    assert_eq!(next(&mut receipts).await.value["message_id"], "direct-only-retry");
    assert!(str_field(&rt.status_report().await["mesh"], "ingressError").contains("direct-only dedup"));

    // Even if the lock becomes available, the M1 dedup record still governs
    // retries for the rest of this daemon's lifetime.
    drop(ledger_owner);
    assert_eq!(handle_mesh_send(&rt, link, 1, &frame, &lanes, &mut gate).await["status"], "accepted");
    assert_eq!(next(&mut receipts).await.value["status"], "delivered");
    assert!(plugin.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn o10_racing_copies_use_one_injection_and_their_own_receipts() {
    use crate::relay::{manifest::Row, tests::TempDir, wire::{Deliver, Listed}};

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
    let receiver = Arc::new(LinkConfig {
        root: root.to_vec(),
        device: Arc::new(recipient.device),
        credential: credential.as_bytes().to_vec(),
    });
    let sender = LinkConfig {
        root: root.to_vec(),
        device: Arc::new(origin.device),
        credential: origin.credential.as_bytes().to_vec(),
    };
    let mesh_dir = rx_mgr.cfg.state_dir.join("mesh");
    let keys = Arc::new(e2ee::Keys::load(&mesh_dir, &receiver).unwrap());
    let handle = Handle {
        published: Default::default(),
        listing: Default::default(),
        config: receiver.clone(),
        crypto: Crypto::Hpke(keys.clone()),
        directory: Arc::new(Mutex::new(
            Directory::open(root, &rx_mgr.cfg.state_dir.join("mesh"), Vec::new()).unwrap(),
        )),
        identity_stamp: identity::mesh_stamp(&rx_mgr.cfg.state_dir),
        scope: "pinned-relay".into(),
        generation: 1,
        commands,
    };
    let announcement = keys.publish(&receiver, NOW).unwrap();
    let manifest = Publisher {
        state: &mesh_dir, root, device: &receiver.device, credential: &receiver.credential,
    }
    .publish_e2ee(NOW, vec![Row {
        id: TARGET.into(), harness: "pi".into(), name: None, cwd: None,
        plaintext: None, endpoint: None,
    }], &announcement).unwrap();
    let recipient_fp = identity::fingerprint(receiver.device.spki());
    let target = {
        let mut directory = handle.directory.lock().unwrap();
        directory.refresh(vec![Listed {
            manifest: base64_encode(&manifest),
            member: base64_encode(&receiver.credential),
            online: vec![TARGET.into()],
        }], NOW).unwrap();
        directory.resolve(&format!("{TARGET}@{recipient_fp}"), NOW).unwrap()
    };
    let expires = manifest::member(root, sender.credential.clone(), NOW).unwrap().evidence.not_after_ms;
    let lanes = engine::delivery_lanes(&rx_mgr);
    let body = "race body";
    let direct_frame = |mid| {
        json!({"type":"send","id":"rpc","to":TARGET,"body":body,"message_id":mid,
               "reply_to":SOURCE,"from_mode":"bypass","created_at_ms":NOW,"expires_at_ms":expires})
    };
    let relay_copy = |mid: &str| {
        let routing = Routing {
            message_id: mid.into(),
            expected_recipient_device_id: identity::fingerprint(handle.config.device.spki()),
            to_session: TARGET.into(),
            from_session: Some(SOURCE.into()),
            reply_to: Some(SOURCE.into()),
            from_mode: "bypass".into(),
            created_at_ms: NOW,
            expires_at_ms: expires,
        };
        let envelope = e2ee::seal(&sender, &target, &routing, body, NOW).unwrap();
        let submission = Submission::sign(
            root,
            &sender.device,
            &sender.credential,
            routing.clone(),
            envelope.as_bytes(),
        )
        .unwrap();
        Deliver {
            origin_device_id: identity::fingerprint(sender.device.spki()),
            member: submission.member,
            dispatch_deadline_ms: routing.expires_at_ms,
            routing,
            opaque: submission.opaque,
        }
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
    let (verified, label, frame, _) = e2ee::validate(&rx_mgr, &handle, &keys, &relay_copy(mid)).await.unwrap();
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
    let wire = relay_copy(mid);
    let (verified, label, frame, _) = e2ee::validate(&rx_mgr, &handle, &keys, &wire).await.unwrap();
    let path = verified.path.clone();
    let mut first = std::pin::pin!(rx_mgr.inject_replay(verified, &label, &frame));
    assert!(futures_util::poll!(&mut first).is_pending());
    let local = next(&mut plugin).await;
    assert_eq!(local.value["body"], body);
    assert_eq!(local.value["reply_to"], format!("{SOURCE}@{}", wire.origin_device_id));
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

    // An acknowledged copy cannot open again, even after ledger recovery.
    rx_mgr
        .with_ingress(|ledger| ledger.ack(&handle.scope, got))
        .unwrap()
        .unwrap();
    rx_mgr.persistence.ledger.lock().unwrap().take();
    assert!(e2ee::validate(&rx_mgr, &handle, &keys, &wire).await.is_err());
    assert!(
        plugin.try_recv().is_err(),
        "reopened ledger allowed relay replay"
    );
    assert!(
        direct.try_recv().is_err(),
        "relay replay emitted a direct receipt"
    );
    assert_eq!(receipts().len(), 1, "rejected reopen must not create another receipt");
}

#[derive(Clone, Copy, PartialEq)]
enum Over {
    Http,
    RpkWs,
    HttpsWs,
}

#[tokio::test]
async fn a_stuck_session_does_not_overflow_its_lane_over_http() {
    a_stuck_session_holds_nothing_else_back(Over::Http).await;
}

#[tokio::test]
async fn a_stuck_session_does_not_overflow_its_lane_over_rpk_websocket() {
    a_stuck_session_holds_nothing_else_back(Over::RpkWs).await;
}

#[tokio::test]
async fn a_stuck_session_does_not_overflow_its_lane_over_https_websocket() {
    a_stuck_session_holds_nothing_else_back(Over::HttpsWs).await;
}

async fn a_stuck_session_holds_nothing_else_back(over: Over) {
    use crate::relay::{http_api, tests::ohttp_wire::OhttpFixture};
    enum Relay {
        Http(OhttpFixture),
        Socket(Fixture),
    }
    const OTHER: &str = "pi/other";
    const BACKLOG: usize = 300;
    // Every request and every wait below has a limit of its own, most of them
    // the budget of one request. Their sum, for a send, a delivery and a receipt
    // of each message, is more than an hour, so the whole has a shorter one.
    tokio::time::timeout(Duration::from_secs(15 * 60), async {
        let mut relay = match over {
            Over::Http => Relay::Http(
                OhttpFixture::start_with(Default::default(), crate::relay::policy::InNetwork)
                    .await,
            ),
            Over::RpkWs => Relay::Socket(Fixture::start().await),
            Over::HttpsWs => Relay::Socket(Fixture::start_proxy().await),
        };
        let ((a, am), (b, bm)) = match &mut relay {
            Relay::Http(fixture) => (
                fixture.add_member("lane-sender"),
                fixture.add_member("lane-recipient"),
            ),
            Relay::Socket(fixture) => (
                add_member(fixture, "lane-sender"),
                add_member(fixture, "lane-recipient"),
            ),
        };
        let (addr, pin, root, clock, temp) = match &relay {
            Relay::Http(f) => (f.addr, f.pin, f.mesh.authority.root_spki(), &f.clock, &f.temp),
            Relay::Socket(f) => (f.addr, f.pin, f.mesh.authority.root_spki(), &f.clock, &f.temp),
        };
        let now = clock.now_ms();
        let at = |session: &str, spki: &[u8]| format!("{session}@{}", identity::fingerprint(spki));
        let target_route = at(TARGET, b.device.spki());
        let other_route = at(OTHER, b.device.spki());
        let source_route = at(SOURCE, a.device.spki());
        let (tx_mgr, mut tx_plugin) = manager_at(&temp.0.join("tx"), SOURCE, now);
        let (rx_mgr, mut stuck) = manager_at(&temp.0.join("rx"), TARGET, now);
        let mut other = add_session(&rx_mgr, OTHER);
        let hop = format!("http://{}{}", addr, http_api::OHTTP_POST_PATH);
        let peer = |device, credential, streaming| {
            Arc::new(Peer {
                addr,
                pin,
                root: root.to_vec(),
                device: Arc::new(device),
                credential,
                fixture_key: FIXTURE_KEY,
                ohttp: (over == Over::Http).then(|| (hop.clone(), streaming)),
                proxy: over == Over::HttpsWs,
            })
        };
        let receiver = attach(&rx_mgr, peer(b.device, bm.as_bytes().to_vec(), "chunked"))
            .await
            .unwrap();
        let sender = attach(&tx_mgr, peer(a.device, am.as_bytes().to_vec(), "poll"))
            .await
            .unwrap();
        sender.refresh().await.unwrap();
        receiver.refresh().await.unwrap();
        // The target takes the first message and never confirms it.
        for index in 0..BACKLOG {
            // The relay delivers in the order of its own clock.
            clock.manual().unwrap().advance(1);
            let sent = tx_mgr
                .send(
                    SOURCE,
                    &target_route,
                    &format!("body {index}"),
                    "",
                    "bypass",
                )
                .await
                .unwrap();
            assert_eq!(sent["authority"], "relay", "{sent}");
        }
        let first = next(&mut stuck).await;
        // Other sessions and receipts pass the stuck one. The relay's clock
        // moves on once more, so this message is queued after the whole
        // backlog: it arrives once the stuck session has taken all it may
        // take, and not at all if that was more than its lane holds. The link
        // may still be taking those when the message is sent.
        clock.manual().unwrap().advance(1);
        tx_mgr
            .send(SOURCE, &other_route, "past", "", "bypass")
            .await
            .unwrap();
        let passed = tokio::time::timeout(BUDGET * 4, other.recv()).await;
        // A link that gave up over a full lane no longer serves commands.
        assert!(receiver.refresh().await.is_ok(), "the relay link ended");
        let passed = passed
            .expect("the stuck session held another back")
            .unwrap();
        assert_eq!(passed.value["body"], "past");
        passed.written.unwrap().send(Ok(())).unwrap();
        let reply = rx_mgr
            .send(OTHER, &source_route, "reply", "", "bypass")
            .await
            .unwrap();
        let got = next(&mut tx_plugin).await;
        got.written.unwrap().send(Ok(())).unwrap();
        let mid = str_field(&reply, "message_id").to_owned();
        tokio::time::timeout(BUDGET, async {
            while rx_mgr.state.lock().unwrap().messages[&mid].status != "delivered" {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("a receipt must pass the stuck session");
        // Once the session recovers, everything arrives once and in order.
        let receipts = || {
            let state = tx_mgr.state.lock().unwrap();
            let sent = state.messages.values();
            sent.filter(|sent| sent.status == "delivered").count()
        };
        let mut push = first;
        for index in 0..BACKLOG {
            assert_eq!(push.value["body"], format!("body {index}"));
            push.written.unwrap().send(Ok(())).unwrap();
            if index + 1 == BACKLOG {
                break;
            }
            let mut arrived = None;
            while_receipts_flow(receipts, async { arrived = stuck.recv().await }).await;
            push = arrived.unwrap();
        }
        // The sender has a receipt for each one, and the link is idle again.
        // Over a WebSocket a relay pushes one receipt each 250 ms poll, 75 s
        // for these, so only the HTTP variant waits for them all.
        if over == Over::Http {
            let all = async {
                while receipts() <= BACKLOG {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            while_receipts_flow(receipts, all).await;
        }
        assert!(receiver.refresh().await.is_ok());
        let stopped = async {
            receiver.stop().await;
            sender.stop().await;
            match relay {
                Relay::Http(fixture) => fixture.stop().await,
                Relay::Socket(fixture) => {
                    fixture.stop().await;
                }
            }
        };
        tokio::time::timeout(BUDGET * 4, stopped)
            .await
            .expect("the links and the relay must stop");
    })
    .await
    .unwrap();
}

/// A fingerprint that the relay directory does not list rules out the relay
/// only: the direct link to that device still takes the message.
#[tokio::test]
async fn a_device_the_relay_does_not_list_is_reached_over_its_direct_link() {
    let mut fixture = Fixture::start().await;
    let (here, here_member) = add_member(&mut fixture, "fp-here");
    let root = fixture.mesh.authority.root_spki().to_vec();
    let (local, _local_plugin) = manager(&fixture.temp.0.join("here"), SOURCE);
    let (link, mut writer) = install_mesh(&local, &[21; 32], &root, "direct", "pi/direct");
    let device = identity::fingerprint(&[21; 32]);
    // A peer that calls itself by the fingerprint of another device.
    let claimed = identity::fingerprint(&[22; 32]);
    let (_liar, _liar_writer) = install_mesh(&local, &[23; 32], &root, &claimed, "pi/liar");
    let relay = attach(
        &local,
        Arc::new(Peer {
            addr: fixture.addr,
            pin: fixture.pin,
            root: root.clone(),
            device: Arc::new(here.device),
            credential: here_member.as_bytes().to_vec(),
            fixture_key: FIXTURE_KEY,
            ohttp: None,
            proxy: false,
        }),
    )
    .await
    .unwrap();
    relay.refresh().await.unwrap();

    let rt = local.clone();
    let query = format!("pi/direct@{device}");
    let mut sent = tokio::spawn(async move { rt.send(SOURCE, &query, "body", "", "bypass").await });
    let request = tokio::select! {
        request = next(&mut writer) => request.value,
        early = &mut sent => panic!("not sent over the direct link: {early:?}"),
    };
    assert_eq!(request["to"], "pi/direct", "{request}");
    ack(
        &local,
        link,
        json!({"type":"send","id":request["id"],"rpc_reply":true,"message_id":request["message_id"],"status":"accepted"}),
    );
    assert_eq!(sent.await.unwrap().unwrap()["status"], "accepted");

    let error = local
        .send(SOURCE, &format!("pi/liar@{claimed}"), "body", "", "bypass")
        .await
        .unwrap_err();
    assert!(error.starts_with("unknown session"), "{error}");

    relay.stop().await;
    fixture.stop().await;
}

#[tokio::test]
async fn an_rpc_outlasts_a_relay_that_answers_after_six_seconds() {
    let fixture = Fixture::start().await;
    let mut client = crate::relay::client::Client::connect(
        fixture.addr,
        fixture.pin,
        fixture.mesh.authority.root_spki(),
        &fixture.mesh.device,
        fixture.mesh.credential.as_bytes(),
    )
    .await
    .unwrap();
    let (arrived, release) = fixture.request_gate.arm();
    let held = async {
        arrived.await.unwrap();
        tokio::time::sleep(Duration::from_secs(6)).await;
        release.send(true).unwrap();
    };
    let (outcome, ()) = tokio::join!(
        call(
            &mut client,
            Request::List {
                v: VERSION,
                id: rpc_id(),
                revision: None,
                watch: false,
            },
        ),
        held
    );
    assert!(matches!(outcome, Ok(Outcome::List { .. })));
}

/// A listing is answered behind the delivery the relay is writing.
#[tokio::test]
async fn an_rpc_waits_while_a_large_delivery_is_still_arriving() {
    use crate::relay::{client::Client, submission::Submission, tests::delivery_wire::add_member};
    let mut fixture = Fixture::start().await;
    let (sender, member) = add_member(&mut fixture, "sender");
    let root = fixture.mesh.authority.root_spki().to_vec();
    let slow = crate::intercom::weak_link::start(fixture.addr, Duration::ZERO, 40 * 1024).await;
    let mut rx = Client::connect(
        slow.addr,
        fixture.pin,
        &root,
        &fixture.mesh.device,
        fixture.mesh.credential.as_bytes(),
    )
    .await
    .unwrap();
    let mut tx = Client::connect(fixture.addr, fixture.pin, &root, &sender.device, member.as_bytes())
        .await
        .unwrap();
    crate::relay::tests::delivery_wire::publish_pair(&fixture, &mut tx, &mut rx, &sender.device, member.as_bytes()).await;
    let routing = Routing {
        message_id: rpc_id(),
        expected_recipient_device_id: identity::fingerprint(fixture.mesh.device.spki()),
        to_session: TARGET.into(),
        from_session: None,
        reply_to: None,
        from_mode: "prompting".into(),
        created_at_ms: NOW,
        expires_at_ms: NOW + 10_000,
    };
    let submission =
        Submission::sign(&root, &sender.device, member.as_bytes(), routing, &vec![7; 600 * 1024]).unwrap();
    let sent = call(
        &mut tx,
        Request::Send {
            v: VERSION,
            id: rpc_id(),
            submission,
        },
    )
    .await
    .unwrap();
    assert!(matches!(sent, Outcome::Accepted { .. }));
    // The relay pushes on its next poll; ask once it is on its way.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let listed = call(
        &mut rx,
        Request::List {
            v: VERSION,
            id: rpc_id(),
            revision: None,
            watch: false,
        },
    )
    .await;
    assert!(matches!(listed, Ok(Outcome::List { .. })));
}

/// A relay link of a manager, through a proxy that can go dark.
async fn linked_through_a_proxy() -> (Fixture, Shared, Running, crate::intercom::weak_link::WeakLink, crate::relay::tests::TempDir) {
    let mut fixture = Fixture::start().await;
    let (joined, member) = crate::relay::tests::delivery_wire::add_member(&mut fixture, "woken");
    let dir = crate::relay::tests::TempDir::new();
    let (rt, _plugin) = manager(&dir.0, TARGET);
    let slow = crate::intercom::weak_link::start(fixture.addr, Duration::ZERO, 0).await;
    let running = attach(
        &rt,
        Arc::new(Peer {
            addr: slow.addr,
            pin: fixture.pin,
            root: fixture.mesh.authority.root_spki().to_vec(),
            device: Arc::new(joined.device),
            credential: member.as_bytes().to_vec(),
            fixture_key: FIXTURE_KEY,
            ohttp: None,
            proxy: false,
        }),
    )
    .await
    .unwrap();
    // Let the link's task start: it notes the wake count it starts with.
    tokio::time::sleep(Duration::from_millis(200)).await;
    (fixture, rt, running, slow, dir)
}

fn relay_up(rt: &Shared) -> bool {
    rt.state.lock().unwrap().incoming.replay.relay.is_some()
}

#[tokio::test]
async fn waking_keeps_a_healthy_relay_link() {
    let (_fixture, rt, running, _slow, _dir) = linked_through_a_proxy().await;
    rt.woke();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(relay_up(&rt));
    running.stop().await;
}

#[tokio::test]
async fn waking_drops_a_dead_relay_link_promptly() {
    let (_fixture, rt, running, slow, _dir) = linked_through_a_proxy().await;
    slow.dark.store(true, std::sync::atomic::Ordering::SeqCst);
    rt.woke();
    tokio::time::timeout(Duration::from_secs(8), async {
        while relay_up(&rt) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the dead link stayed");
    running.stop().await;
}

/// Two managers on one relay, and the address the first sends to.
async fn a_relay_pair() -> (Fixture, [Shared; 2], [Running; 2], String, mpsc::Receiver<LocalPush>) {
    let mut fixture = Fixture::start().await;
    let (a, am) = crate::relay::tests::delivery_wire::add_member(&mut fixture, "queue-sender");
    let (b, bm) = crate::relay::tests::delivery_wire::add_member(&mut fixture, "queue-recipient");
    let to = format!("{TARGET}@{}", identity::fingerprint(b.device.spki()));
    let (tx_mgr, _) = manager(&fixture.temp.0.join("tx"), SOURCE);
    let (rx_mgr, plugin) = manager(&fixture.temp.0.join("rx"), TARGET);
    let peer = |device, credential| {
        Arc::new(Peer {
            addr: fixture.addr,
            pin: fixture.pin,
            root: fixture.mesh.authority.root_spki().to_vec(),
            device: Arc::new(device),
            credential,
            fixture_key: FIXTURE_KEY,
            ohttp: None,
            proxy: false,
        })
    };
    let receiver = attach(&rx_mgr, peer(b.device, bm.as_bytes().to_vec())).await.unwrap();
    let sender = attach(&tx_mgr, peer(a.device, am.as_bytes().to_vec())).await.unwrap();
    receiver.refresh().await.unwrap();
    sender.refresh().await.unwrap();
    (fixture, [tx_mgr, rx_mgr], [sender, receiver], to, plugin)
}

#[tokio::test]
async fn a_send_taken_near_the_end_of_its_wait_has_the_whole_budget_of_an_rpc() {
    let (fixture, [tx, _rx], [sender, _receiver], to, _plugin) = a_relay_pair().await;
    let stalled = sender.stall();
    let sent = tokio::spawn(async move { tx.send(SOURCE, &to, "body", "", "bypass").await });
    tokio::time::sleep(Duration::from_secs(11)).await;
    let (arrived, release) = fixture.request_gate.arm();
    stalled.send(()).unwrap();
    arrived.await.unwrap();
    // More than was left of the wait in the queue.
    tokio::time::sleep(Duration::from_secs(7)).await;
    release.send(true).unwrap();
    let sent = sent.await.unwrap().unwrap();
    assert_eq!(sent["status"], "accepted", "{sent}");
    assert!(relay_up(&_rx), "the link was dropped");
    sender.refresh().await.expect("the link was dropped");
}

#[tokio::test]
async fn a_send_that_never_left_the_queue_is_reported_as_not_sent() {
    let (fixture, [tx, _rx], [sender, _receiver], to, _plugin) = a_relay_pair().await;
    let stalled = sender.stall();
    // An extension of the previous version gives up on a request after 30s.
    let sent = tokio::time::timeout(
        Duration::from_secs(16),
        tx.send(SOURCE, &to, "body", "", "bypass"),
    )
    .await
    .expect("no answer while the link was busy")
    .unwrap();
    assert_eq!(sent["status"], "unavailable", "{sent}");
    let (mut arrived, _release) = fixture.request_gate.arm();
    stalled.send(()).unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(arrived.try_recv().is_err(), "a send given up on was made");
}

/// A send over a Direct link that has not been answered: the link, and the
/// request it was given.
async fn an_unanswered_direct_send(
    dir: &Path,
) -> (Shared, LinkId, tokio::task::JoinHandle<Value>, Value, [mpsc::Receiver<LocalPush>; 2]) {
    let (rt, plugin) = manager(dir, SOURCE);
    let (link, mut writer) = install_mesh(&rt, &[21; 32], &[9; 32], "direct", "pi/direct");
    let sending = rt.clone();
    let sent = tokio::spawn(async move {
        sending.send(SOURCE, "pi/direct", "body", "", "bypass").await.unwrap()
    });
    let request = next(&mut writer).await.value;
    (rt, link, sent, request, [plugin, writer])
}

/// Move the clock by `ms`, once the wait for the answer is armed.
async fn pass_ack_wait(rt: &Shared, ms: u64) {
    let manual = rt.clock.manual().unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while !manual.status().pending.iter().any(|timer| timer.label == "intercom-send-ack") {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("not waiting for the answer");
    manual.advance(ms);
    tokio::time::sleep(Duration::from_millis(50)).await;
}

fn traffic(rt: &Shared, link: LinkId) -> Arc<crate::intercom::mesh::transport::Traffic> {
    rt.state.lock().unwrap().links.try_get(link).unwrap().connection.traffic.clone()
}

fn accept(rt: &Shared, link: LinkId, request: &Value) {
    ack(
        rt,
        link,
        json!({"type":"send","id":request["id"],"rpc_reply":true,"message_id":request["message_id"],"status":"accepted"}),
    );
}

#[tokio::test]
async fn a_small_send_behind_a_large_one_waits_for_it() {
    let dir = crate::relay::tests::TempDir::new();
    let (rt, link, sent, request, _held) = an_unanswered_direct_send(&dir.0).await;
    traffic(&rt, link).queued(1 << 20);
    pass_ack_wait(&rt, 17_000).await;
    assert!(!sent.is_finished(), "gave up with a large frame still going out");
    accept(&rt, link, &request);
    assert_eq!(sent.await.unwrap()["status"], "accepted");
}

#[tokio::test]
async fn a_send_waits_while_a_large_frame_is_arriving() {
    let dir = crate::relay::tests::TempDir::new();
    let (rt, link, sent, request, _held) = an_unanswered_direct_send(&dir.0).await;
    traffic(&rt, link).inbound.fetch_add(64 * 1024, std::sync::atomic::Ordering::Relaxed);
    pass_ack_wait(&rt, 17_000).await;
    assert!(!sent.is_finished(), "gave up with the reply still coming");
    accept(&rt, link, &request);
    assert_eq!(sent.await.unwrap()["status"], "accepted");
}

#[tokio::test]
async fn traffic_does_not_keep_an_unanswered_send_waiting_for_ever() {
    let dir = crate::relay::tests::TempDir::new();
    let (rt, link, sent, _request, _held) = an_unanswered_direct_send(&dir.0).await;
    let traffic = traffic(&rt, link);
    // 15s and the 64s a transfer may add, with bytes arriving throughout.
    for _ in 0..16 {
        traffic.inbound.fetch_add(64 * 1024, std::sync::atomic::Ordering::Relaxed);
        if sent.is_finished() {
            break;
        }
        pass_ack_wait(&rt, 5_500).await;
    }
    assert!(sent.is_finished(), "still waiting");
    assert_eq!(sent.await.unwrap()["status"], "unknown");
}

/// A reservation that fails has written nothing. Reported `unknown`, the
/// message would be given up and later ones would pass it.
#[tokio::test]
async fn a_relay_delivery_whose_reservation_fails_is_left_to_be_retried() {
    let tmp = crate::relay::tests::TempDir::new();
    let (rt, mut plugin) = manager(&tmp.0, TARGET);
    rt.with_ingress(|ledger| ledger.fail_next_reserve()).unwrap();
    let verified = Verified {
        key: Key {
            root: identity::fingerprint(&[3; 32]),
            origin: identity::fingerprint(&[4; 32]),
            id: "reserve-fails".into(),
        },
        path: PathTaken::Relay {
            scope: "scope".into(),
            generation: 1,
            recipient: identity::fingerprint(&[5; 32]),
            commitment: [0; 32],
        },
        lifetime: Lifetime {
            created_at_ms: NOW,
            expires_at_ms: NOW + 1_000,
        },
    };
    let frame = json!({"session_id":TARGET,"from":SOURCE,"reply_to":SOURCE,
        "from_mode":"prompting","body":"once"});
    assert_eq!(
        rt.inject_replay(verified.clone(), "machine", &frame).await,
        replay::InjectionOutcome::RetryableNoWrite,
    );
    assert!(plugin.try_recv().is_err());
    let receipts: i64 = rusqlite::Connection::open(tmp.0.join("mesh/device-ingress.sqlite3"))
        .unwrap()
        .query_row("SELECT count(*) FROM receipt_outbox", [], |row| row.get(0))
        .unwrap();
    assert_eq!(receipts, 0, "a receipt would end the message");
}

/// Direct has no redelivery: with nothing reserved the sender is told so.
#[tokio::test]
async fn a_direct_delivery_whose_reservation_fails_is_reported_dropped() {
    let dir = crate::relay::tests::TempDir::new();
    let (rt, mut plugin) = manager(&dir.0, TARGET);
    let (link, mut writer) = install_mesh(&rt, &[14; 32], &[13; 32], "peer", TARGET);
    let lanes = engine::delivery_lanes(&rt);
    rt.with_ingress(|ledger| ledger.fail_next_reserve()).unwrap();
    let response = replay::direct(
        &rt,
        link,
        1,
        &json!({"type":"send","id":"rpc","message_id":"not-reserved","to":TARGET,
            "body":"body","created_at_ms":NOW,"expires_at_ms":NOW+1000}),
        &lanes,
    )
    .await;
    assert_eq!(response["status"], "accepted", "{response}");
    let receipt = next(&mut writer).await.value;
    assert_eq!(receipt["status"], "dropped", "{receipt}");
    assert!(plugin.try_recv().is_err());
    lanes.shutdown().await;
}

/// After one delivery is left to be retried, nothing later of its session may
/// be written on the same connection: it would arrive first.
#[tokio::test]
async fn nothing_overtakes_a_delivery_left_to_be_retried() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let mut fixture = Fixture::start().await;
        let (a, am) = add_member(&mut fixture, "order-sender");
        let (b, bm) = add_member(&mut fixture, "order-receiver");
        let (tx_mgr, _tx_plugin) = manager(&fixture.temp.0.join("tx"), SOURCE);
        let (rx_mgr, mut rx_plugin) = manager(&fixture.temp.0.join("rx"), TARGET);
        let peer = |device, credential| {
            Arc::new(Peer {
                addr: fixture.addr,
                pin: fixture.pin,
                root: fixture.mesh.authority.root_spki().to_vec(),
                device: Arc::new(device),
                credential,
                fixture_key: FIXTURE_KEY,
                ohttp: None,
                proxy: false,
            })
        };
        let route = format!("{TARGET}@{}", identity::fingerprint(b.device.spki()));
        let receiver = attach(&rx_mgr, peer(b.device, bm.as_bytes().to_vec()))
            .await
            .unwrap();
        let sender = attach(&tx_mgr, peer(a.device, am.as_bytes().to_vec()))
            .await
            .unwrap();
        sender.refresh().await.unwrap();
        for index in 0..4 {
            tx_mgr
                .send(SOURCE, &route, &format!("body {index}"), "", "bypass")
                .await
                .unwrap();
        }
        let first = next(&mut rx_plugin).await;
        assert_eq!(first.value["body"], "body 0");
        // The others queue up behind it; the next one cannot be reserved.
        tokio::time::sleep(Duration::from_secs(2)).await;
        rx_mgr
            .with_ingress(|ledger| ledger.fail_next_reserve())
            .unwrap();
        first.written.unwrap().send(Ok(())).unwrap();
        while !receiver.task.is_finished() {
            if let Ok(push) = rx_plugin.try_recv() {
                panic!("written after the retried one: {}", push.value["body"]);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(rx_plugin.try_recv().is_err(), "written after the retried one");
        receiver.stop().await;
        sender.stop().await;
        fixture.stop().await;
    })
    .await
    .unwrap();
}

/// A directory the relay cannot list must not cost the connection.
#[tokio::test]
async fn an_oversized_directory_keeps_the_link_and_the_last_directory() {
    const OTHER: &str = "pi/other";
    tokio::time::timeout(Duration::from_secs(60), async {
        let mut fixture = Fixture::start_listing_at_most(2).await;
        let (a, am) = add_member(&mut fixture, "overflow-a");
        let (b, bm) = add_member(&mut fixture, "overflow-b");
        let (a_mgr, _a_plugin) = manager_at(&fixture.temp.0.join("a"), SOURCE, NOW);
        let (b_mgr, _b_plugin) = manager_at(&fixture.temp.0.join("b"), TARGET, NOW);
        let peer = |device, credential| {
            Arc::new(Peer {
                addr: fixture.addr,
                pin: fixture.pin,
                root: fixture.mesh.authority.root_spki().to_vec(),
                device: Arc::new(device),
                credential,
                fixture_key: FIXTURE_KEY,
                ohttp: None,
                proxy: false,
            })
        };
        let b_device = identity::fingerprint(b.device.spki());
        let second = attach(&b_mgr, peer(b.device, bm.as_bytes().to_vec()))
            .await
            .unwrap();
        let first = attach(&a_mgr, peer(a.device, am.as_bytes().to_vec()))
            .await
            .unwrap();
        first.refresh().await.unwrap();
        let route = format!("{TARGET}@{b_device}");
        let resolves = || first.handle.directory.lock().unwrap().resolve(&route, NOW).is_ok();
        assert!(resolves());
        let reason = || a_mgr.state.lock().unwrap().incoming.replay.relay_status.reason;
        // A third row takes the directory over what the relay lists.
        let mut more = add_session(&b_mgr, OTHER);
        b_mgr.state.lock().unwrap().mesh.wake.clone().notify_waiters();
        tokio::time::timeout(BUDGET * 2, async {
            loop {
                assert!(first.refresh().await.is_ok(), "the relay link ended");
                if !reason().is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("the overflow was never reported");
        assert!(reason().contains("directory too large"), "{}", reason());
        assert!(resolves(), "the last verified directory was dropped");
        more.close();
        second.stop().await;
        first.stop().await;
    })
    .await
    .unwrap();
}

/// An unchanged directory keeps routing, and still expires on this device.
#[tokio::test]
async fn an_unchanged_directory_is_kept_and_still_expires() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let mut fixture = Fixture::start().await;
        let (a, am) = add_member(&mut fixture, "revision-a");
        let (b, bm) = add_member(&mut fixture, "revision-b");
        let (a_mgr, _a_plugin) = manager_at(&fixture.temp.0.join("a"), SOURCE, NOW);
        let (b_mgr, _b_plugin) = manager_at(&fixture.temp.0.join("b"), TARGET, NOW);
        let peer = |device, credential| {
            Arc::new(Peer {
                addr: fixture.addr,
                pin: fixture.pin,
                root: fixture.mesh.authority.root_spki().to_vec(),
                device: Arc::new(device),
                credential,
                fixture_key: FIXTURE_KEY,
                ohttp: None,
                proxy: false,
            })
        };
        let b_device = identity::fingerprint(b.device.spki());
        let second = attach(&b_mgr, peer(b.device, bm.as_bytes().to_vec()))
            .await
            .unwrap();
        let first = attach(&a_mgr, peer(a.device, am.as_bytes().to_vec()))
            .await
            .unwrap();
        first.refresh().await.unwrap();
        let held = first.handle.listing.lock().unwrap().revision.clone();
        assert!(!held.is_empty(), "no revision was asked for");
        let route = format!("{TARGET}@{b_device}");
        let resolves = |now| first.handle.directory.lock().unwrap().resolve(&route, now).is_ok();
        first.refresh().await.unwrap();
        assert_eq!(first.handle.listing.lock().unwrap().revision, held);
        assert!(resolves(NOW));
        // The relay's clock stands still: only this device's moves on.
        let later = NOW + 365 * 24 * 60 * 60 * 1000;
        a_mgr.clock.manual().unwrap().advance(later - NOW);
        first.refresh().await.unwrap();
        assert!(!resolves(later), "an expired entry survived an unchanged list");
        second.stop().await;
        first.stop().await;
    })
    .await
    .unwrap();
}

/// Directory traffic of an idle mesh: a `list` every 3 s as before revisions,
/// the same answered unchanged, and the pushed revision every 20 s.
#[tokio::test]
async fn list_bytes_per_minute_of_an_idle_mesh() {
    use crate::relay::wire::{self, Reply};
    const LISTS: usize = 24 * 60 * 60 / 3;
    const PUSHES: usize = 24 * 60 * 60 / 20;
    for devices in [5, 30] {
        tokio::time::timeout(Duration::from_secs(60), async {
            let mut fixture = Fixture::start().await;
            let mut clients = Vec::new();
            let mut manifest_bytes = 0;
            for index in 0..devices {
                let name = format!("bytes-{index}");
                let (joined, member) = add_member(&mut fixture, &name);
                let config = LinkConfig {
                    root: fixture.mesh.authority.root_spki().to_vec(),
                    device: Arc::new(joined.device),
                    credential: member.as_bytes().to_vec(),
                };
                let mut client = Client::connect(
                    fixture.addr,
                    fixture.pin,
                    &config.root,
                    &config.device,
                    &config.credential,
                )
                .await
                .unwrap();
                let dir = fixture.temp.0.join(&name);
                let announcement = e2ee::Keys::load(&dir, &config)
                    .unwrap()
                    .publish(&config, NOW)
                    .unwrap();
                let rows = ["a", "b"]
                    .map(|session| manifest::Row {
                        id: format!("pi/{index:08}-0000-4000-8000-00000000000{session}"),
                        harness: "pi".into(),
                        name: Some(format!("session {session} of device {index}")),
                        cwd: Some("/home/someone/workshop/some-project".into()),
                        plaintext: None,
                        endpoint: None,
                    })
                    .to_vec();
                let signed = Publisher {
                    state: &dir,
                    root: &config.root,
                    device: &config.device,
                    credential: &config.credential,
                }
                .publish_e2ee(NOW, rows, &announcement)
                .unwrap();
                manifest_bytes = signed.len();
                let request = Request::Snapshot {
                    v: VERSION,
                    id: rpc_id(),
                    member: base64_encode(&config.credential),
                    manifest: base64_encode(&signed),
                };
                assert!(matches!(
                    client.call(request).await.unwrap(),
                    Outcome::Snapshot { .. }
                ));
                clients.push(client);
            }
            // Request and reply as text frames, per device and minute.
            let mut held = String::new();
            let mut exchange = [0; 2];
            for (round, bytes) in [None, Some(())].into_iter().zip(&mut exchange) {
                let request = |revision: Option<String>| Request::List {
                    v: VERSION,
                    id: rpc_id(),
                    revision,
                    watch: false,
                };
                if round.is_some() {
                    let Outcome::List {
                        revision: Some(revision),
                        ..
                    } = clients[0].call(request(Some(String::new()))).await.unwrap()
                    else {
                        panic!("no revision")
                    };
                    held = revision;
                }
                let sent = request(round.map(|()| held.clone()));
                let id = sent.id().to_owned();
                let size = |message| match message {
                    Some(tokio_tungstenite::tungstenite::Message::Text(text)) => text.len(),
                    _ => panic!("not a frame"),
                };
                let sent_bytes = size(wire::frame(&sent));
                let outcome = clients[0].call(sent).await.unwrap();
                *bytes = sent_bytes
                    + size(wire::frame(&Reply {
                        id: &id,
                        rpc_reply: true,
                        outcome,
                    }));
            }
            let push = match wire::frame(&wire::Push::Directory(wire::DirectoryPush {
                revision: held.clone(),
            })) {
                Some(tokio_tungstenite::tungstenite::Message::Text(text)) => text.len(),
                _ => panic!("not a frame"),
            };
            let [full, unchanged] = exchange.map(|bytes| bytes * LISTS);
            let pushed = push * PUSHES;
            println!(
                "{devices} devices, manifest {manifest_bytes} B, list reply {} B, push {push} B; \
                 per device and day: {full} B ({LISTS} requests) -> unchanged {unchanged} B \
                 ({LISTS} requests) -> pushed {pushed} B (0 requests, {PUSHES} pushes)",
                exchange[0]
            );
            assert!(unchanged * 10 < full && pushed * 10 < unchanged);
            drop(clients);
            fixture.stop().await;
        })
        .await
        .unwrap();
    }
}

/// Forwards to the relay until told to fall silent, leaving the connection up.
async fn forwarder(to: std::net::SocketAddr) -> (std::net::SocketAddr, Arc<std::sync::atomic::AtomicBool>) {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let silent = Arc::new(AtomicBool::new(false));
    let cut = silent.clone();
    tokio::spawn(async move {
        while let Ok((down, _)) = listener.accept().await {
            let up = tokio::net::TcpStream::connect(to).await.unwrap();
            let (down_read, down_write) = down.into_split();
            let (up_read, up_write) = up.into_split();
            for (mut from, mut into) in [(down_read, up_write), (up_read, down_write)] {
                let cut = cut.clone();
                tokio::spawn(async move {
                    let mut bytes = vec![0; 64 * 1024];
                    while let Ok(read @ 1..) = from.read(&mut bytes).await {
                        if !cut.load(Ordering::SeqCst) && into.write_all(&bytes[..read]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        }
    });
    (addr, silent)
}

fn watched_peer(fixture: &Fixture, addr: std::net::SocketAddr, name: &str, device: crate::intercom::mesh::identity::DeviceIdentity, credential: Vec<u8>) -> Arc<Peer> {
    let _ = name;
    Arc::new(Peer {
        addr,
        pin: fixture.pin,
        root: fixture.mesh.authority.root_spki().to_vec(),
        device: Arc::new(device),
        credential,
        fixture_key: FIXTURE_KEY,
        ohttp: None,
        proxy: false,
    })
}

/// The manager lists once, then only when told that something changed.
#[tokio::test]
async fn an_idle_link_does_not_list_and_a_change_reaches_it_promptly() {
    use std::sync::atomic::Ordering;
    tokio::time::timeout(Duration::from_secs(60), async {
        let mut fixture = Fixture::start().await;
        let (a, am) = add_member(&mut fixture, "push-a");
        let (b, bm) = add_member(&mut fixture, "push-b");
        let (a_mgr, _a_plugin) = manager_at(&fixture.temp.0.join("a"), SOURCE, NOW);
        let (b_mgr, _b_plugin) = manager_at(&fixture.temp.0.join("b"), TARGET, NOW);
        let b_device = identity::fingerprint(b.device.spki());
        let first = attach(&a_mgr, watched_peer(&fixture, fixture.addr, "a", a.device, am.as_bytes().to_vec()))
            .await
            .unwrap();
        // Past the first tick, which may publish.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let idle = fixture.lists.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(7)).await;
        assert_eq!(fixture.lists.load(Ordering::SeqCst), idle, "listed while idle");
        let held = || first.handle.listing.lock().unwrap().revision.clone();
        let before = held();
        let started = std::time::Instant::now();
        let second = attach(&b_mgr, watched_peer(&fixture, fixture.addr, "b", b.device, bm.as_bytes().to_vec()))
            .await
            .unwrap();
        let route = format!("{TARGET}@{b_device}");
        while first.handle.directory.lock().unwrap().resolve(&route, NOW).is_err() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        assert_ne!(held(), before);
        second.stop().await;
        first.stop().await;
        fixture.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_relay_that_falls_silent_is_still_noticed() {
    use std::sync::atomic::Ordering;
    tokio::time::timeout(Duration::from_secs(60), async {
        let mut fixture = Fixture::start().await;
        let (a, am) = add_member(&mut fixture, "silent-a");
        let (a_mgr, _a_plugin) = manager_at(&fixture.temp.0.join("a"), SOURCE, NOW);
        let (addr, silent) = forwarder(fixture.addr).await;
        let link = attach(&a_mgr, watched_peer(&fixture, addr, "a", a.device, am.as_bytes().to_vec()))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(link.refresh().await.is_ok());
        silent.store(true, Ordering::SeqCst);
        let started = std::time::Instant::now();
        while !link.task.is_finished() {
            assert!(started.elapsed() < Duration::from_secs(19), "not noticed");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        println!("a silent relay was noticed after {:?}", started.elapsed());
        link.stop().await;
        fixture.stop().await;
    })
    .await
    .unwrap();
}

/// A relay from before revisions is listed at every refresh, as it always was.
#[tokio::test]
async fn an_older_relay_is_still_listed_every_refresh() {
    use crate::relay::{policy, serve};
    use std::sync::atomic::Ordering;
    tokio::time::timeout(Duration::from_secs(60), async {
        let (temp, mesh) = Fixture::mesh();
        let root = mesh.authority.root_spki().to_vec();
        let mut tenants = policy::EnrolledTenants::default();
        tenants.enroll(&root, identity::fingerprint(&root)).unwrap();
        let mut fixture = Fixture::start_with_options(
            temp,
            mesh,
            vec![root],
            policy::RelayPolicy::new(policy::MemberAuthenticator, policy::InNetwork, tenants),
            serve::Options {
                legacy: true,
                ..Default::default()
            },
        )
        .await;
        let (a, am) = add_member(&mut fixture, "older-a");
        let (a_mgr, _a_plugin) = manager_at(&fixture.temp.0.join("a"), SOURCE, NOW);
        let link = attach(&a_mgr, watched_peer(&fixture, fixture.addr, "a", a.device, am.as_bytes().to_vec()))
            .await
            .unwrap();
        let connected = fixture.lists.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(7)).await;
        assert!(fixture.lists.load(Ordering::SeqCst) >= connected + 2);
        assert!(link.refresh().await.is_ok());
        link.stop().await;
        fixture.stop().await;
    })
    .await
    .unwrap();
}

/// The status must not outlive the overflow, also when the directory that can
/// be listed again is the very one still held.
#[tokio::test]
async fn an_overflow_status_clears_when_the_directory_returns_to_the_one_held() {
    use crate::relay::tests::delivery_wire::add_member;
    tokio::time::timeout(Duration::from_secs(60), async {
        let mut fixture = Fixture::start_listing_at_most(2).await;
        let mut members = ["a", "b", "c"].map(|name| {
            let (joined, member) = add_member(&mut fixture, &format!("returns-{name}"));
            let (rt, plugin) = manager_at(&fixture.temp.0.join(name), &format!("pi/returns-{name}"), NOW);
            (joined, member, rt, plugin)
        })
        .into_iter();
        let mut next_link = || {
            let (joined, member, rt, plugin) = members.next().unwrap();
            let peer = watched_peer(&fixture, fixture.addr, "", joined.device, member.as_bytes().to_vec());
            async move { (attach(&rt, peer).await.unwrap(), rt, plugin) }
        };
        let (first, a_mgr, _a) = next_link().await;
        let (second, _b_mgr, _b) = next_link().await;
        let reason = || a_mgr.state.lock().unwrap().incoming.replay.relay_status.reason;
        let settle = |want_empty: bool| async move {
            while reason().is_empty() != want_empty {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        // `a` holds the directory of two devices.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let (third, _c_mgr, _c) = next_link().await;
        tokio::time::timeout(Duration::from_secs(5), settle(false))
            .await
            .expect("the overflow was never reported");
        third.stop().await;
        tokio::time::timeout(Duration::from_secs(5), settle(true))
            .await
            .expect("the overflow status stayed");
        second.stop().await;
        first.stop().await;
        fixture.stop().await;
    })
    .await
    .unwrap();
}

/// A frame that is still arriving is a sign of life, however long it takes.
#[tokio::test]
async fn a_large_delivery_on_a_slow_link_arrives_once_without_a_reconnect() {
    use crate::relay::tests::delivery_wire::add_member;
    for rate in [64 * 1024, 32 * 1024] {
        tokio::time::timeout(Duration::from_secs(90), async {
            let mut fixture = Fixture::start().await;
            let (a, am) = add_member(&mut fixture, "slow-sender");
            let (b, bm) = add_member(&mut fixture, "slow-receiver");
            let (tx_mgr, _tx_plugin) = manager(&fixture.temp.0.join("tx"), SOURCE);
            let (rx_mgr, mut rx_plugin) = manager(&fixture.temp.0.join("rx"), TARGET);
            let slow = crate::intercom::weak_link::start(fixture.addr, Duration::ZERO, rate).await;
            let route = format!("{TARGET}@{}", identity::fingerprint(b.device.spki()));
            let receiver = attach(&rx_mgr, watched_peer(&fixture, slow.addr, "", b.device, bm.as_bytes().to_vec()))
                .await
                .unwrap();
            let sender = attach(&tx_mgr, watched_peer(&fixture, fixture.addr, "", a.device, am.as_bytes().to_vec()))
                .await
                .unwrap();
            sender.refresh().await.unwrap();
            let body = "x".repeat(600 * 1024);
            let started = std::time::Instant::now();
            tx_mgr
                .send(SOURCE, &route, &body, "", "bypass")
                .await
                .unwrap();
            let push = tokio::time::timeout(Duration::from_secs(60), async {
                loop {
                    tokio::select! {
                        push = rx_plugin.recv() => break push.unwrap(),
                        _ = tokio::time::sleep(Duration::from_millis(100)) => {
                            assert!(!receiver.task.is_finished(), "dropped after {:?} at {rate} B/s", started.elapsed());
                        }
                    }
                }
            })
            .await
            .unwrap();
            println!("{rate} B/s: arrived after {:?}", started.elapsed());
            assert_eq!(push.value["body"].as_str().unwrap().len(), body.len());
            push.written.unwrap().send(Ok(())).unwrap();
            assert!(tokio::time::timeout(Duration::from_secs(4), rx_plugin.recv()).await.is_err());
            assert!(!receiver.task.is_finished(), "dropped after delivery");
            receiver.stop().await;
            sender.stop().await;
            fixture.stop().await;
        })
        .await
        .unwrap();
    }
}

/// A receiver may not be sent so far ahead that its replies wait behind
/// deliveries for longer than it gives them.
#[tokio::test]
async fn a_backlog_on_a_slow_link_arrives_once_in_order() {
    use crate::relay::tests::delivery_wire::add_member;
    // 1.1 MiB on the wire: 35 s of a 30 KiB/s link, past what a reply is given.
    const MESSAGES: usize = 100;
    const RATE: usize = 30 * 1024;
    tokio::time::timeout(Duration::from_secs(240), async {
        let mut fixture = Fixture::start().await;
        let (a, am) = add_member(&mut fixture, "backlog-sender");
        let (b, bm) = add_member(&mut fixture, "backlog-receiver");
        let (tx_mgr, _tx_plugin) = manager(&fixture.temp.0.join("tx"), SOURCE);
        let (rx_mgr, mut rx_plugin) = manager(&fixture.temp.0.join("rx"), TARGET);
        let slow = crate::intercom::weak_link::start(fixture.addr, Duration::ZERO, RATE).await;
        let route = format!("{TARGET}@{}", identity::fingerprint(b.device.spki()));
        let receiver = attach(&rx_mgr, watched_peer(&fixture, slow.addr, "", b.device, bm.as_bytes().to_vec()))
            .await
            .unwrap();
        let sender = attach(&tx_mgr, watched_peer(&fixture, fixture.addr, "", a.device, am.as_bytes().to_vec()))
            .await
            .unwrap();
        sender.refresh().await.unwrap();
        let body = "x".repeat(8 * 1024);
        let started = std::time::Instant::now();
        for index in 0..MESSAGES {
            tx_mgr
                .send(SOURCE, &route, &format!("{index} {body}"), "", "bypass")
                .await
                .unwrap();
        }
        let mut got = 0;
        while got < MESSAGES {
            tokio::select! {
                push = rx_plugin.recv() => {
                    let push = push.unwrap();
                    let text = push.value["body"].as_str().unwrap();
                    assert_eq!(text.split(' ').next().unwrap(), got.to_string(), "at {RATE} B/s");
                    push.written.unwrap().send(Ok(())).unwrap();
                    got += 1;
                }
                _ = tokio::time::sleep(Duration::from_millis(100)) => {
                    assert!(!receiver.task.is_finished(), "dropped at {RATE} B/s after {got} in {:?}", started.elapsed());
                }
            }
        }
        println!("{RATE} B/s: {MESSAGES} delivered in {:?}", started.elapsed());
        assert!(!receiver.task.is_finished(), "dropped at {RATE} B/s");
        receiver.stop().await;
        sender.stop().await;
        fixture.stop().await;
    })
    .await
    .unwrap();
}
