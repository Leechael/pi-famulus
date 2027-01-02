use super::*;
use pi_famulus::intercom::config::Config;
use pi_famulus::intercom::mesh::commands::{
    create, invite, invite_with_options, join, leave, revoke,
};
use pi_famulus::intercom::mesh::handshake::{accept, dial, LocalIdentity};
use pi_famulus::intercom::mesh::identity::{
    fingerprint, load_issued, load_mesh, CredentialKind, MeshIdentity,
};
use pi_famulus::intercom::mesh::{
    DRAIN_GRACE_MS, FIRST_BYTE_MS, PING_INTERVAL_MS, PONG_WAIT_MS, PRE_ADMISSION_LIMIT,
};
use serde_json::json;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

pub(crate) fn configure_mesh(fixture: &Fixture, extra: &str) {
    fixture.config(extra);
    let path = fixture.root.join("client.toml");
    let text = fs::read_to_string(&path)
        .unwrap()
        .replace("local_only = true", "local_only = false");
    fs::write(path, text).unwrap();
}

fn mesh_home(fixture: &Fixture) -> Config {
    Config {
        state_dir: fixture.root.join("state"),
        name: "node".into(),
        local_only: true,
        ..Config::default()
    }
}

pub(crate) fn provision_root(fixture: &Fixture, name: &str) {
    fs::create_dir_all(fixture.root.join("state")).unwrap();
    create(&mesh_home(fixture), Some(name), 0).unwrap();
}

fn redeem_member(root: &Fixture, member: &Fixture) {
    use pi_famulus::intercom::mesh::identity::{install_own_member, RootAuthority};
    let first = ready_mesh(member);
    let credential = RootAuthority::load(&root.root.join("state/mesh"))
        .unwrap()
        .admit_first(
            first.presentation.as_bytes(),
            first.device.spki(),
            0,
            7 * 86_400_000,
        )
        .unwrap();
    install_own_member(
        &first.dir,
        &first.root_spki,
        first.device.spki(),
        credential.as_bytes(),
        0,
        0,
    )
    .unwrap();
}

pub(crate) fn join_from(root: &Fixture, member: &Fixture, name: &str) {
    fs::create_dir_all(member.root.join("state")).unwrap();
    let token = invite(&mesh_home(root), Some("1h"), false, 0)
        .unwrap()
        .stdout;
    join(&mesh_home(member), &token, Some(name), 0).unwrap();
}

fn daemon_status(fixture: &Fixture) -> Value {
    let mut peer = Peer::new(UnixStream::connect(&fixture.sock).unwrap());
    peer.ok(json!({"op":"status"}))["report"].clone()
}

pub(crate) fn wait_listening(fixture: &Fixture) -> String {
    let deadline = fixture.deadline(TIMEOUT);
    loop {
        let status = daemon_status(fixture);
        if let Some(listener) = status["mesh"]["listener"].as_str() {
            if let Some(rest) = listener.strip_prefix("listening ") {
                return rest.to_string();
            }
        }
        assert!(
            deadline.alive(),
            "mesh listener never bound: {}",
            fixture.log()
        );
        fixture.tick_within(&deadline);
    }
}

pub(crate) fn wait_peer_state(fixture: &Fixture, needle: &str) {
    let deadline = fixture.deadline(TIMEOUT);
    loop {
        let status = daemon_status(fixture);
        let peers = status["mesh"]["peers"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if (needle == "disconnected"
            && status["mesh"]["liveSockets"] == 0
            && peers.iter().all(|peer| {
                !peer["state"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("connected"))
            }))
            || peers.iter().any(|peer| {
                peer["state"]
                    .as_str()
                    .is_some_and(|state| state.starts_with(needle))
            })
        {
            return;
        }
        assert!(
            deadline.alive(),
            "mesh peer never {needle}: {status} log={}",
            fixture.log()
        );
        fixture.tick_within(&deadline);
    }
}

#[test]
fn mesh_invite_cli_enforces_maximum_ttl() {
    let fixture = Fixture::new();
    provision_root(&fixture, "root");
    let max = fixture.run(&["mesh", "invite", "--ttl", "24h", "--json"]);
    assert_cli_ok(&max);
    assert!(serde_json::from_slice::<Value>(&max.stdout).unwrap()["token"].is_string());
    let excess = fixture.run(&["mesh", "invite", "--ttl", "86400001ms"]);
    assert!(!excess.status.success());
    assert!(excess.stdout.is_empty());
    assert!(String::from_utf8_lossy(&excess.stderr).contains("invite TTL must not exceed 24h"));
}

#[test]
fn mesh_without_identity_does_not_enable_mesh_status() {
    let mut fixture = Fixture::new();
    let bind = reserve_addr();
    let addr = bind.local_addr().unwrap().to_string();
    fixture.config(&format!("[mesh]\nlisten = '{addr}'\n"));
    fixture.start();
    let status = daemon_status(&fixture);
    assert_eq!(status["mesh"]["state"], "inactive", "{status}");
    assert_eq!(status["mesh"]["reason"], "local_only", "{status}");
    assert!(
        std::net::TcpListener::bind(&addr).is_ok(),
        "mesh bound a port while inactive: {status}"
    );
}

#[test]
fn mesh_identity_ignores_leftover_server_without_legacy_status() {
    let mut fixture = Fixture::new();
    provision_root(&fixture, "rooty");
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let server = format!("http://{}", probe.local_addr().unwrap());
    configure_mesh(&fixture, "[mesh]\nlisten = '127.0.0.1:0'\n");
    let path = fixture.root.join("client.toml");
    let mut text = fs::read_to_string(&path).unwrap();
    text = text.replacen(
        "[mesh]",
        &format!("server = '{server}'\ntoken = 'legacy-token'\n[mesh]"),
        1,
    );
    fs::write(&path, text).unwrap();
    fixture.start();
    wait_listening(&fixture);
    let status = daemon_status(&fixture);
    assert!(status["mesh"].get("legacyRelay").is_none(), "{status}");
    fixture.let_pass(5_000);
    thread::sleep(Duration::from_secs(3));
    probe.set_nonblocking(true).unwrap();
    assert!(
        probe.accept().is_err(),
        "legacy relay connected to the configured server"
    );
    assert!(daemon_status(&fixture)["mesh"].get("legacyRelay").is_none());
}

#[test]
fn two_members_connect_without_pinning_keys() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    leaf.start();
    wait_listening(&leaf);
    wait_peer_state(&leaf, "connected");
    wait_peer_state(&root, "connected");
}

fn wait_member(fixture: &Fixture) {
    let deadline = fixture.deadline(TIMEOUT);
    loop {
        if let MeshIdentity::Ready(loaded) = load_mesh(&fixture.root.join("state/mesh")) {
            if loaded.kind == CredentialKind::Member {
                return;
            }
        }
        assert!(
            deadline.alive(),
            "never became member: {} log={}",
            daemon_status(fixture),
            fixture.log()
        );
        fixture.tick_within(&deadline);
    }
}

fn wait_listed(fixture: &Fixture, id: &str) {
    wait_listed_on(fixture, id, &[]);
}

fn wait_listed_on(fixture: &Fixture, id: &str, publishers: &[&Fixture]) {
    let deadline = fixture.deadline(TIMEOUT);
    loop {
        if fixture.sessions().iter().any(|row| row["id"] == id) {
            return;
        }
        assert!(
            deadline.alive(),
            "session {id} never listed: {:?}",
            fixture.sessions()
        );
        fixture.tick_within(&deadline);
        for publisher in publishers {
            publisher.tick_within(&deadline);
        }
    }
}

/// Waits until `fixture`'s daemon records idle subscription `id` as `status`.
/// A subscription crosses processes and a link, which takes real time and
/// no daemon time, so the clock is not stepped.
fn wait_idle_record(fixture: &Fixture, id: &str, status: &str) {
    let deadline = Instant::now() + RESPONSE_TIMEOUT;
    loop {
        let reply = fixture
            .connect()
            .call(json!({"op":"idle_status","subscription_id":id}));
        if reply["status"] == status {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "idle subscription {id} never became {status}: {reply}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn connect_listed_pair(root: &mut Fixture, leaf: &mut Fixture) {
    provision_root(root, "rooty");
    join_from(root, leaf, "leaf");
    configure_mesh(root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(root);
    configure_mesh(
        leaf,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    leaf.start();
    wait_peer_state(leaf, "connected");
    wait_peer_state(root, "connected");
}

#[test]
fn mesh_new_session_is_published_during_steady_send_traffic() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    connect_listed_pair(&mut root, &mut leaf);
    let mut root_peer = root.plugin("root-session", "idle");
    let mut leaf_peer = leaf.plugin("leaf-session", "idle");
    root.let_pass(500);
    leaf.let_pass(500);
    wait_listed(&leaf, "pi/root-session");
    let _extra = root.plugin("late-session", "idle");
    for _ in 0..20 {
        let _ = leaf_peer.call(json!({
            "op": "send",
            "to": "pi/root-session",
            "body": "traffic"
        }));
        let _ = root_peer.call(json!({
            "op": "send",
            "to": "pi/leaf-session",
            "body": "traffic"
        }));
        leaf.let_pass(250);
        root.let_pass(250);
        if leaf
            .sessions()
            .iter()
            .any(|row| row["id"] == "pi/late-session")
        {
            return;
        }
    }
    panic!(
        "late session never listed under traffic: {:?}",
        leaf.sessions()
    );
}

#[test]
fn mesh_first_status_asks_to_reach_the_root_before_expiry() {
    let mut leaf = Fixture::new();
    let root = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&leaf, "[mesh]\nlisten = '127.0.0.1:0'\n");
    leaf.start();
    wait_listening(&leaf);
    let status = daemon_status(&leaf);
    assert_eq!(status["mesh"]["credentialKind"], "first", "{status}");
    let reason = status["mesh"]["reason"].as_str().unwrap_or("");
    assert!(
        reason.contains("first credential: connect to the root machine before"),
        "{status}"
    );
}

#[test]
fn mesh_first_contact_with_root_becomes_member_without_dropping_the_link() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    connect_listed_pair(&mut root, &mut leaf);
    let mut root_peer = root.plugin("root-session", "idle");
    let mut leaf_peer = leaf.plugin("leaf-session", "idle");
    root.let_pass(1_000);
    leaf.let_pass(1_000);
    wait_listed(&leaf, "pi/root-session");
    wait_member(&leaf);
    let mesh_dir = leaf.root.join("state/mesh");
    let MeshIdentity::Ready(loaded) = load_mesh(&mesh_dir) else {
        panic!("leaf mesh identity missing after connect");
    };
    assert_eq!(loaded.kind, CredentialKind::Member, "leaf still on First");
    assert!(
        loaded.not_after >= 6 * 86_400_000,
        "member lifetime too short: {}",
        loaded.not_after
    );
    assert_eq!(daemon_status(&leaf)["mesh"]["liveSockets"], 1);
    let mut manager = manager_status_connection(&leaf);
    let status = manager.request_ok(json!({"type":"status"}));
    assert_eq!(status["messaging"]["state"], "active", "{status}");
    // In a mesh a machine goes by its device name, not by `messaging.name`.
    assert_eq!(status["messaging"]["name"], "leaf", "{status}");
    assert_eq!(status["messaging"]["connected_peers"], 1, "{status}");
    let bridge = daemon_status(&leaf);
    for removed in [
        "relay",
        "relay_error",
        "relay_retry_at",
        "relay_conflicts",
        "server",
    ] {
        assert!(
            bridge.get(removed).is_none(),
            "legacy status field {removed}: {bridge}"
        );
    }
    assert!(bridge["mesh"].get("legacyRelay").is_none(), "{bridge}");
    assert!(
        daemon_status(&leaf)["mesh"]["renewalDueAt"].is_number(),
        "renewalDueAt missing after member install: {}",
        daemon_status(&leaf)
    );
    let sent = leaf_peer.ok(json!({
        "op": "send",
        "to": "pi/root-session",
        "body": "after-upgrade"
    }));
    assert_eq!(sent["status"], "accepted", "{sent}");
    let deliver = root_peer.event_stepping(&root, "deliver", 5_000);
    assert_eq!(deliver["body"], "after-upgrade", "{deliver}");
}

#[test]
fn mesh_empty_authenticated_name_falls_back_to_fingerprint() {
    let mut root = Fixture::new();
    let peer = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &peer, "\u{200b}\u{202e}");
    redeem_member(&root, &peer);
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let peer_identity = local_identity(&peer);
    let fp = fingerprint(peer_identity.device_spki());
    let rt = mesh_rt();
    let mut connection = dial_on(&rt, peer_identity, &addr, 0).unwrap();
    rt.block_on(advertise_pi(&mut connection, "pi/fallback"));
    wait_listed(&root, "pi/fallback");
    let row = root
        .sessions()
        .into_iter()
        .find(|row| row["id"] == "pi/fallback")
        .unwrap();
    assert_eq!(row["machine_name"], &fp[..8], "{row}");
    assert_eq!(row["machine_id"], &fp[..8], "{row}");
}

#[test]
fn mesh_upgraded_first_socket_outlives_the_invite() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let first = ready_mesh(&leaf);
    assert_eq!(first.kind, CredentialKind::First);
    let rt = mesh_rt();
    let mut peer = dial_on(&rt, local_identity(&leaf), &addr, 0).unwrap();
    rt.block_on(async {
        let upgrade = tokio::time::timeout(TIMEOUT, peer.read_text())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&upgrade).unwrap()["type"],
            "credential"
        );
    });
    wait_peer_state(&root, "connected");
    super::common::clock_request(
        &root.root.join("manager"),
        json!({"type":"clock_advance","ms":first.not_after + 5 * 60_000 + 1}),
    );
    // The raw peer never installs or presents the upgrade. The root has to
    // remember the expiry of what it issued, on this very socket.
    rt.block_on(async {
        let status = async {
            peer.send_text(&json!({"type":"status","id":"after-invite"}).to_string())
                .await
                .unwrap();
            loop {
                let text = peer
                    .read_text()
                    .await
                    .expect("upgraded socket closed at the old invite deadline");
                let value: Value = serde_json::from_str(&text).unwrap();
                if value["id"] == "after-invite" {
                    assert_eq!(value["type"], "status", "{value}");
                    break;
                }
            }
        };
        tokio::time::timeout(TIMEOUT, status).await.unwrap();
    });
    assert_eq!(daemon_status(&root)["mesh"]["liveSockets"], 1);
}

#[test]
fn mesh_lost_first_upgrade_retries_only_for_the_original_device() {
    let mut root = Fixture::new();
    let original = Fixture::new();
    let other = Fixture::new();
    provision_root(&root, "rooty");
    let token = invite(&mesh_home(&root), Some("1h"), false, 0)
        .unwrap()
        .stdout;
    for (fixture, name) in [(&original, "original"), (&other, "other")] {
        fs::create_dir_all(fixture.root.join("state")).unwrap();
        join(&mesh_home(fixture), &token, Some(name), 0).unwrap();
    }
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let rt = mesh_rt();
    let local = local_identity(&original);
    let credential_on = |now| {
        let mut conn =
            dial_on(&rt, local.clone(), &addr, now).expect("original First could not reconnect");
        rt.block_on(async {
            let text = tokio::time::timeout(TIMEOUT, conn.read_text())
                .await
                .unwrap()
                .unwrap();
            let frame: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(frame["type"], "credential", "{frame}");
            frame["credential"].as_str().unwrap().to_owned()
        })
    };
    // Read the bytes as an observer but deliberately do not install them, as
    // if the peer crashed before its credential write reached disk.
    let original_credential = credential_on(0);
    assert_eq!(ready_mesh(&original).kind, CredentialKind::First);
    root.let_pass(1_000);
    let retry_credential = credential_on(1_000);
    assert_eq!(
        retry_credential, original_credential,
        "retry changed the signed Member or its expiry"
    );
    assert!(dial_on(&rt, local_identity(&other), &addr, 1_000).is_err());

    let fp = fingerprint(local.device_spki());
    root.stop();
    revoke(&mesh_home(&root), Some(&fp), None).unwrap();
    configure_mesh(&root, &format!("[mesh]\nlisten = '{addr}'\n"));
    root.start();
    assert_eq!(wait_listening(&root), addr);
    assert!(
        dial_on(&rt, local, &addr, 0).is_err(),
        "revoked original device retried its invite"
    );
    wait_root_handshake_log(&root, "inbound handshake: Revoked");
    assert!(no_connected_link(&root));
}

#[test]
fn mesh_expired_members_recover_when_the_root_returns() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    let bind_root = reserve_addr();
    let bind_leaf = reserve_addr();
    let addr_root = bind_root.local_addr().unwrap().to_string();
    let addr_leaf = bind_leaf.local_addr().unwrap().to_string();
    configure_mesh(
        &root,
        &format!("[mesh]\nlisten = '{addr_root}'\n[[mesh.peers]]\naddress = '{addr_leaf}'\n"),
    );
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '{addr_leaf}'\n[[mesh.peers]]\naddress = '{addr_root}'\n"),
    );
    root.start();
    leaf.start();
    wait_peer_state(&root, "connected");
    wait_peer_state(&leaf, "connected");
    let mut leaf_peer = leaf.plugin("leaf-session", "idle");
    wait_member(&leaf);
    let before = ready_mesh(&leaf);
    assert_eq!(before.kind, CredentialKind::Member);
    let clock_status = |fixture: &Fixture| {
        super::common::clock_request(
            &fixture.root.join("manager"),
            json!({"type":"clock_status"}),
        )["now_ms"]
            .as_u64()
            .unwrap()
    };
    assert!(
        clock_status(&leaf) < before.not_after,
        "member must still be valid when root stops"
    );
    root.stop();
    assert!(
        TcpStream::connect(&addr_root).is_err(),
        "root listener is still up"
    );
    wait_peer_state(&leaf, "backoff");

    let restart_ms = before.not_after + 5 * 60_000 + 2_000;
    let jump = restart_ms.checked_sub(clock_status(&leaf)).unwrap();
    super::common::clock_request(
        &leaf.root.join("manager"),
        json!({"type":"clock_advance","ms":jump}),
    );
    assert_eq!(clock_status(&leaf), restart_ms);
    assert_eq!(
        ready_mesh(&leaf).presentation.as_bytes(),
        before.presentation.as_bytes(),
        "leaf unexpectedly renewed while the root was stopped"
    );
    assert_eq!(daemon_status(&leaf)["mesh"]["liveSockets"], 0);
    root.start_with(
        &[],
        &[("PI_FAMULUS_TEST_CLOCK_START_MS", &restart_ms.to_string())],
    );
    let mut root_peer = root.plugin("root-session", "idle");
    let deadline = leaf.deadline(Duration::from_secs(10));
    loop {
        if let MeshIdentity::Ready(loaded) = load_mesh(&leaf.root.join("state/mesh")) {
            if loaded.kind == CredentialKind::Member && loaded.not_after > before.not_after {
                break;
            }
        }
        assert!(
            deadline.alive(),
            "leaf did not renew after expiry leaf={} root={} log={}\nbefore={:?}",
            daemon_status(&leaf),
            daemon_status(&root),
            leaf.log(),
            before.not_after
        );
        leaf.tick_within(&deadline);
        root.tick_within(&deadline);
    }
    // Each daemon dials the other, and the root's redial backoff is daemon
    // time, which the loop above steps while the member's handshake takes
    // wall time: two connections can be in flight at once. The tie-break
    // then closes one of them, with whatever was sent on it, so a
    // "connected" row and a listed session may both belong to the
    // connection about to lose. Wait for the one surviving link, as
    // `simultaneous_dial_ends_with_one_link_each` does, and for the root's
    // session to be listed over it.
    wait_arbitration_settled(&leaf, &root);
    wait_listed_on(&leaf, "pi/root-session", &[&root]);
    let sent = leaf_peer.ok(json!({
        "op": "send",
        "to": "pi/root-session",
        "body": "after-recover"
    }));
    assert_eq!(sent["status"], "accepted", "{sent}");
    let deliver = root_peer.event_stepping(&root, "deliver", 8_000);
    assert_eq!(deliver["body"], "after-recover", "{deliver}");
}

/// The root renews an expired member on the connection the root dialled, and
/// no link comes of that connection: the member dials back with its new
/// credential. The root has to know that member as the device behind the
/// address it has just dialled. When it did not, the member's admission woke
/// the root's dialer, which dialled the address again; the duplicate went to
/// the tie-break, and for one of the two key orders that replaced the link
/// the member was already sending on ("link closed", then "unknown session"
/// until the replacement had a directory). No daemon clock is stepped from
/// the restart until both daemons report the link, and nothing else wakes
/// the root's dialer meanwhile, so a second dial can only be that one.
#[test]
fn mesh_root_does_not_redial_a_member_it_has_just_renewed() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    let bind_root = reserve_addr();
    let bind_leaf = reserve_addr();
    let addr_root = bind_root.local_addr().unwrap().to_string();
    let addr_leaf = bind_leaf.local_addr().unwrap().to_string();
    configure_mesh(
        &root,
        &format!("[mesh]\nlisten = '{addr_root}'\n[[mesh.peers]]\naddress = '{addr_leaf}'\n"),
    );
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '{addr_leaf}'\n[[mesh.peers]]\naddress = '{addr_root}'\n"),
    );
    root.start();
    leaf.start();
    wait_peer_state(&root, "connected");
    wait_peer_state(&leaf, "connected");
    let mut leaf_peer = leaf.plugin("leaf-session", "idle");
    wait_member(&leaf);
    let before = ready_mesh(&leaf);
    root.stop();
    wait_peer_state(&leaf, "backoff");
    let restart_ms = before.not_after + 5 * 60_000 + 2_000;
    let leaf_now =
        super::common::clock_request(&leaf.root.join("manager"), json!({"type":"clock_status"}))
            ["now_ms"]
            .as_u64()
            .unwrap();
    super::common::clock_request(
        &leaf.root.join("manager"),
        json!({"type":"clock_advance","ms":restart_ms.checked_sub(leaf_now).unwrap()}),
    );
    // The jump fires the member's pending redial, which finds the root down.
    // Let that attempt end, so the member dials next only once it is renewed.
    let parked = Instant::now() + TIMEOUT;
    loop {
        let status = daemon_status(&leaf);
        if status["mesh"]["peers"].as_array().is_some_and(|peers| {
            peers
                .iter()
                .any(|peer| peer["retryAt"].as_u64().is_some_and(|at| at > restart_ms))
        }) {
            break;
        }
        assert!(
            Instant::now() < parked,
            "member never went back to waiting: {status}"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(daemon_status(&leaf)["mesh"]["liveSockets"], 0);
    let leaf_handshakes = daemon_status(&leaf)["mesh"]["handshakes"].as_u64().unwrap();
    root.start_with(
        &[],
        &[("PI_FAMULUS_TEST_CLOCK_START_MS", &restart_ms.to_string())],
    );
    wait_peer_state_wall(&root, "connected");
    wait_peer_state_wall(&leaf, "connected");
    wait_arbitration_settled(&leaf, &root);
    let (on_root, on_leaf) = (daemon_status(&root), daemon_status(&leaf));
    // The root: its own dial, which carried the renewal, and the member's.
    assert_eq!(
        on_root["mesh"]["handshakes"], 2,
        "the root dialled a member that had just reconnected: root={on_root} leaf={on_leaf}"
    );
    assert_eq!(
        on_leaf["mesh"]["handshakes"],
        leaf_handshakes + 2,
        "root={on_root} leaf={on_leaf}"
    );
    let mut root_peer = root.plugin("root-session", "idle");
    wait_listed_on(&leaf, "pi/root-session", &[&root]);
    let sent = leaf_peer.ok(json!({
        "op": "send",
        "to": "pi/root-session",
        "body": "after-renewal"
    }));
    assert_eq!(sent["status"], "accepted", "{sent}");
    let deliver = root_peer.event_stepping(&root, "deliver", 8_000);
    assert_eq!(deliver["body"], "after-renewal", "{deliver}");
    // The first reading can come before a second dial has connected and been
    // counted. Registering the root's session above also woke the root's
    // dialer once more, as any local session change does, so a dialer that
    // began waiting just after the member's admission dials now. A second
    // dial from either wake has had every round trip since then to connect:
    // let it finish, and read both counts again.
    wait_arbitration_settled(&leaf, &root);
    let (on_root, on_leaf) = (daemon_status(&root), daemon_status(&leaf));
    assert_eq!(
        on_root["mesh"]["handshakes"], 2,
        "the root dialled the member again while its link was in use: root={on_root} leaf={on_leaf}"
    );
    assert_eq!(
        on_leaf["mesh"]["handshakes"],
        leaf_handshakes + 2,
        "root={on_root} leaf={on_leaf}"
    );
}

#[test]
fn mesh_half_life_renewal_extends_peer_expiry_and_keeps_links() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    let bind_root = reserve_addr();
    let bind_leaf = reserve_addr();
    let addr_root = bind_root.local_addr().unwrap().to_string();
    let addr_leaf = bind_leaf.local_addr().unwrap().to_string();
    configure_mesh(
        &root,
        &format!("[mesh]\nlisten = '{addr_root}'\n[[mesh.peers]]\naddress = '{addr_leaf}'\n"),
    );
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '{addr_leaf}'\n[[mesh.peers]]\naddress = '{addr_root}'\n"),
    );
    root.start();
    leaf.start();
    wait_peer_state(&root, "connected");
    wait_peer_state(&leaf, "connected");
    let mut root_peer = root.plugin("root-session", "idle");
    let mut leaf_peer = leaf.plugin("leaf-session", "idle");
    wait_member(&leaf);
    root.let_pass(1_000);
    leaf.let_pass(1_000);
    wait_listed_on(&leaf, "pi/root-session", &[&root]);
    let MeshIdentity::Ready(before) = load_mesh(&leaf.root.join("state/mesh")) else {
        panic!("leaf identity missing");
    };
    let jump = 3 * 86_400_000 + 12 * 3_600_000 + 90_000;
    super::common::clock_request(
        &root.root.join("manager"),
        json!({"type":"clock_advance","ms":jump}),
    );
    super::common::clock_request(
        &leaf.root.join("manager"),
        json!({"type":"clock_advance","ms":jump}),
    );
    let deadline = leaf.deadline(TIMEOUT);
    loop {
        if let MeshIdentity::Ready(loaded) = load_mesh(&leaf.root.join("state/mesh")) {
            if loaded.not_after > before.not_after {
                break;
            }
        }
        assert!(deadline.alive(), "half-life renewal did not arrive");
        leaf.tick_within(&deadline);
        root.tick_within(&deadline);
    }
    assert_eq!(daemon_status(&leaf)["mesh"]["liveSockets"], 1);
    let sent = leaf_peer.ok(json!({
        "op": "send",
        "to": "pi/root-session",
        "body": "after-half-life"
    }));
    assert_eq!(sent["status"], "accepted", "{sent}");
    let deliver = root_peer.event_stepping(&root, "deliver", 5_000);
    assert_eq!(deliver["body"], "after-half-life", "{deliver}");
}

#[test]
fn mesh_leave_after_install_tears_the_mesh_down() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    connect_listed_pair(&mut root, &mut leaf);
    assert_eq!(daemon_status(&leaf)["mesh"]["liveSockets"], 1);
    leave(&mesh_home(&leaf), true, false, false).unwrap();
    let deadline = leaf.deadline(Duration::from_secs(10));
    loop {
        let status = daemon_status(&leaf);
        if status["mesh"]["state"] != "active" && status["mesh"]["liveSockets"] == 0 {
            break;
        }
        assert!(deadline.alive(), "leave did not stop mesh: {status}");
        leaf.tick_within(&deadline);
    }
}

#[test]
fn mesh_first_member_install_does_not_restart_messaging() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    leaf.start();
    wait_peer_state(&leaf, "connected");
    let before = daemon_status(&leaf);
    let handshakes = before["mesh"]["handshakes"].as_u64().unwrap();
    let sockets = before["mesh"]["liveSockets"].as_u64().unwrap();
    let generations = before["mesh"]["liveGenerations"].as_u64().unwrap();
    let deadline = leaf.deadline(Duration::from_secs(10));
    loop {
        if let MeshIdentity::Ready(loaded) = load_mesh(&leaf.root.join("state/mesh")) {
            if loaded.kind == CredentialKind::Member {
                break;
            }
        }
        assert!(
            deadline.alive(),
            "never became member: {}",
            daemon_status(&leaf)
        );
        leaf.tick_within(&deadline);
        root.tick_within(&deadline);
    }
    leaf.let_pass(1_000);
    root.let_pass(1_000);
    let after = daemon_status(&leaf);
    assert_eq!(
        after["mesh"]["handshakes"], handshakes,
        "{before} -> {after}"
    );
    assert_eq!(after["mesh"]["liveSockets"], sockets, "{before} -> {after}");
    assert_eq!(
        after["mesh"]["liveGenerations"], generations,
        "{before} -> {after}"
    );
    assert_eq!(after["mesh"]["liveSockets"], 1, "{after}");
    assert!(after["mesh"]["renewalDueAt"].is_number(), "{after}");
}

#[test]
fn mesh_leave_during_self_install_still_tears_the_mesh_down() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    let hold_path = leaf.root.join("hold-install");
    fs::write(&hold_path, []).unwrap();
    let hold = hold_path.to_str().unwrap().to_string();
    leaf.start_with(&[], &[("PI_FAMULUS_MESH_HOLD_INSTALL", &hold)]);
    wait_peer_state(&root, "connected");
    leave(&mesh_home(&leaf), true, false, false).unwrap();
    fs::remove_file(&hold_path).unwrap();
    let deadline = leaf.deadline(Duration::from_secs(10));
    loop {
        let status = daemon_status(&leaf);
        if status["mesh"]["state"] != "active" && status["mesh"]["liveSockets"] == 0 {
            break;
        }
        assert!(
            deadline.alive(),
            "leave during install did not stop mesh: {status}"
        );
        leaf.tick_within(&deadline);
    }
}

#[test]
fn mesh_renewal_only_application_frame_closes_with_1002_and_is_not_listed() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    connect_listed_pair(&mut root, &mut leaf);
    let deadline = leaf.deadline(Duration::from_secs(10));
    loop {
        if let MeshIdentity::Ready(loaded) = load_mesh(&leaf.root.join("state/mesh")) {
            if loaded.kind == CredentialKind::Member {
                break;
            }
        }
        assert!(deadline.alive(), "leaf never became member");
        leaf.tick_within(&deadline);
        root.tick_within(&deadline);
    }
    leaf.stop();
    let jump = 7 * 86_400_000 + 5 * 60_000 + 2_000;
    super::common::clock_request(
        &root.root.join("manager"),
        json!({"type":"clock_advance","ms":jump}),
    );
    root.let_pass(2_000);
    let addr = wait_listening(&root);
    let local = local_identity(&leaf);
    let rt = mesh_rt();
    let mut established = match dial_on(&rt, local, &addr, jump) {
        Ok(established) => established,
        Err(error) => panic!(
            "expired member dial failed: {error:?} root={}",
            daemon_status(&root)
        ),
    };
    rt.block_on(async {
        established
            .send_text(
                r#"{"type":"snapshot","sessions":[{"id":"pi/dest","name":"dest","harness":"pi"}]}"#,
            )
            .await
            .unwrap();
    });
    let code = rt.block_on(async { established.read_close_code().await });
    assert_eq!(code, Some(1002), "renewal-only snapshot must 1002");
    root.let_pass(500);
    assert!(
        root.sessions().iter().all(|row| row["id"] != "pi/dest"),
        "renewal-only peer listed: {:?}",
        root.sessions()
    );
}

#[test]
fn mesh_member_renews_through_a_peer_without_reaching_the_root() {
    let mut root = Fixture::new();
    let mut hub = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &hub, "hub");
    join_from(&root, &leaf, "leaf");
    let bind_root = reserve_addr();
    let bind_hub = reserve_addr();
    let bind_leaf = reserve_addr();
    let addr_root = bind_root.local_addr().unwrap().to_string();
    let addr_hub = bind_hub.local_addr().unwrap().to_string();
    let addr_leaf = bind_leaf.local_addr().unwrap().to_string();
    configure_mesh(
        &root,
        &format!("[mesh]\nlisten = '{addr_root}'\n[[mesh.peers]]\naddress = '{addr_hub}'\n"),
    );
    configure_mesh(
        &hub,
        &format!(
            "[mesh]\nlisten = '{addr_hub}'\n[[mesh.peers]]\naddress = '{addr_root}'\n[[mesh.peers]]\naddress = '{addr_leaf}'\n"
        ),
    );
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '{addr_leaf}'\n[[mesh.peers]]\naddress = '{addr_root}'\n[[mesh.peers]]\naddress = '{addr_hub}'\n"),
    );
    root.start();
    hub.start();
    leaf.start();
    wait_peer_state(&leaf, "connected");
    wait_peer_state(&hub, "connected");
    wait_member(&leaf);
    let MeshIdentity::Ready(before) = load_mesh(&leaf.root.join("state/mesh")) else {
        panic!("leaf identity missing");
    };
    leaf.stop();
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '{addr_leaf}'\n[[mesh.peers]]\naddress = '{addr_hub}'\n"),
    );
    leaf.start();
    wait_peer_state(&leaf, "connected");
    let jump = 3 * 86_400_000 + 12 * 3_600_000 + 90_000;
    super::common::clock_request(
        &root.root.join("manager"),
        json!({"type":"clock_advance","ms":jump}),
    );
    super::common::clock_request(
        &hub.root.join("manager"),
        json!({"type":"clock_advance","ms":jump}),
    );
    super::common::clock_request(
        &leaf.root.join("manager"),
        json!({"type":"clock_advance","ms":jump}),
    );
    let deadline = leaf.deadline(TIMEOUT);
    loop {
        if let MeshIdentity::Ready(loaded) = load_mesh(&leaf.root.join("state/mesh")) {
            if loaded.not_after > before.not_after {
                break;
            }
        }
        assert!(
            deadline.alive(),
            "bundle renewal did not reach the leaf leaf={} hub={} root={}",
            daemon_status(&leaf),
            daemon_status(&hub),
            daemon_status(&root)
        );
        leaf.tick_within(&deadline);
        hub.tick_within(&deadline);
        root.tick_within(&deadline);
    }
}

#[test]
fn mesh_forged_bundle_is_ignored_and_the_link_stays_up() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let local = local_identity(&leaf);
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local, &addr, 0).unwrap();
    let deadline = root.deadline(Duration::from_secs(8));
    loop {
        if daemon_status(&root)["mesh"]["liveSockets"] == 1 {
            break;
        }
        assert!(deadline.alive(), "inbound link never up");
        root.tick_within(&deadline);
    }
    let MeshIdentity::Ready(leaf_id) = load_mesh(&leaf.root.join("state/mesh")) else {
        panic!("leaf identity");
    };
    let mut forged = leaf_id.presentation.as_bytes().to_vec();
    if let Some(last) = forged.last_mut() {
        *last ^= 0xff;
    }
    let other = Fixture::new();
    let stranger = Fixture::new();
    provision_root(&other, "other");
    join_from(&other, &stranger, "stranger");
    let MeshIdentity::Ready(first) = load_mesh(&stranger.root.join("state/mesh")) else {
        panic!("first");
    };
    let MeshIdentity::Ready(before_root) = load_mesh(&root.root.join("state/mesh")) else {
        panic!("root identity");
    };
    let before_issued = load_issued(&root.root.join("state/mesh"));
    let bundle = json!({
        "type": "credential_bundle",
        "v": 1,
        "credentials": [
            test_b64(&forged),
            test_b64(first.presentation.as_bytes()),
            test_b64(&[2, 1, 2, 3, 4, 5, 6, 7])
        ]
    });
    rt.block_on(async {
        established.send_text(&bundle.to_string()).await.unwrap();
    });
    root.let_pass(500);
    assert_eq!(daemon_status(&root)["mesh"]["liveSockets"], 1);
    let MeshIdentity::Ready(after_root) = load_mesh(&root.root.join("state/mesh")) else {
        panic!("root identity");
    };
    assert_eq!(after_root.not_after, before_root.not_after);
    assert_eq!(load_issued(&root.root.join("state/mesh")), before_issued);
}

#[test]
fn established_peers_do_not_consume_pending_source_slots() {
    let mut root = Fixture::new();
    let peers = [Fixture::new(), Fixture::new(), Fixture::new()];
    provision_root(&root, "rooty");
    for (n, peer) in peers.iter().enumerate() {
        join_from(&root, peer, &format!("peer-{n}"));
    }
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let rt = mesh_rt();
    let mut links = Vec::new();
    for peer in &peers {
        let mut link = dial_on(&rt, local_identity(peer), &addr, 0).unwrap();
        rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(3), link.read_text())
                .await
                .unwrap()
                .unwrap();
        });
        links.push(link);
    }
    assert_eq!(daemon_status(&root)["mesh"]["liveSockets"], 3);
}

#[test]
fn mesh_revoked_invite_never_opens_a_routable_root_session() {
    let mut root = Fixture::new();
    let member = Fixture::new();
    provision_root(&root, "rooty");
    let token = invite(&mesh_home(&root), Some("1h"), false, 0)
        .unwrap()
        .stdout;
    fs::create_dir_all(member.root.join("state")).unwrap();
    join(&mesh_home(&member), &token, Some("member"), 0).unwrap();
    let first = ready_mesh(&member);
    let verified = pi_famulus::intercom::mesh::identity::verify(
        &first.root_spki,
        Some(first.presentation.as_bytes()),
        first.device.spki(),
        0,
    )
    .unwrap();
    let invite_id: String = verified
        .invite_id
        .unwrap()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    revoke(&mesh_home(&root), None, Some(&invite_id)).unwrap();
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let rt = mesh_rt();
    if let Ok(mut established) = dial_on(&rt, local_identity(&member), &addr, 0) {
        let first_frame = rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(2), established.read_text()).await
        });
        assert!(
            matches!(first_frame, Ok(Err(_))),
            "revoked invite became live: {first_frame:?}"
        );
    }
    assert_eq!(daemon_status(&root)["mesh"]["liveSockets"], 0);
}

#[test]
fn redeemed_invite_does_not_open_live_access_for_another_device() {
    let mut root = Fixture::new();
    let peer = Fixture::new();
    let other = Fixture::new();
    provision_root(&root, "rooty");
    let token = invite(&mesh_home(&root), Some("1h"), false, 0)
        .unwrap()
        .stdout;
    for (fixture, name) in [(&peer, "peer"), (&other, "other")] {
        fs::create_dir_all(fixture.root.join("state")).unwrap();
        join(&mesh_home(fixture), &token, Some(name), 0).unwrap();
    }
    redeem_member(&root, &peer);
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let rt = mesh_rt();
    assert!(dial_on(&rt, local_identity(&other), &addr, 0).is_err());
    wait_root_handshake_log(&root, "inbound handshake: InviteReused");
    assert_eq!(daemon_status(&root)["mesh"]["liveSockets"], 0);
    let _member = dial_on(&rt, local_identity(&peer), &addr, 0).unwrap();
    wait_peer_state(&root, "connected");
}

#[test]
fn mesh_revoked_device_is_refused_at_the_root() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let leaf_id = local_identity(&leaf);
    let leaf_fp = fingerprint(leaf_id.device_spki());
    let rt = mesh_rt();
    drop(dial_on(&rt, leaf_id.clone(), &addr, 0).unwrap());
    root.stop();
    revoke(&mesh_home(&root), Some(&leaf_fp), None).unwrap();
    assert!(!load_issued(&root.root.join("state/mesh")).contains_key(&leaf_fp));
    configure_mesh(&root, &format!("[mesh]\nlisten = '{addr}'\n"));
    root.start();
    assert_eq!(wait_listening(&root), addr);
    // A TCP connection is necessary but not sufficient: prove the restarted
    // root saw this credential and refused it, rather than hitting ECONNREFUSED.
    assert!(dial_on(&rt, leaf_id, &addr, 0).is_err());
    wait_root_handshake_log(&root, "inbound handshake: Revoked");
    assert!(no_connected_link(&root));
}

fn wait_root_handshake_log(root: &Fixture, expected: &str) {
    let deadline = root.deadline(TIMEOUT);
    loop {
        let logs = ["serve.log", "manager/manager.log", "manager/daemon.stderr"]
            .map(|path| {
                let contents = fs::read_to_string(root.root.join(path)).unwrap_or_default();
                format!("{path}:\n{contents}")
            })
            .join("\n");
        // The remote TCP failure can be visible before the listener task has
        // written its diagnostic. A missing diagnostic still fails on timeout.
        if logs.contains(expected) {
            return;
        }
        assert!(
            deadline.alive(),
            "missing {expected:?} in root handshake logs:\n{logs}"
        );
        root.tick_within(&deadline);
    }
}

#[test]
fn mesh_rekey_at_configured_address_retires_old_route() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    let bind = reserve_addr();
    let addr = bind.local_addr().unwrap();
    configure_mesh(&leaf, &format!("[mesh]\nlisten = '{addr}'\n"));
    configure_mesh(
        &root,
        &format!("[mesh]\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    leaf.start();
    assert_eq!(wait_listening(&leaf), addr.to_string());
    root.start();
    wait_peer_state(&root, "connected-outbound");
    let mut caller = root.connect();
    assert!(caller.ok(json!({"op":"status","machine":"leaf"}))["report"].is_object());
    let old = fingerprint(ready_mesh(&leaf).device.spki());

    leaf.stop();
    wait_peer_state(&root, "disconnected");
    leave(&mesh_home(&leaf), true, false, false).unwrap();
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    let new = fingerprint(ready_mesh(&leaf).device.spki());
    assert_ne!(new, old);
    leaf.start();
    assert_eq!(wait_listening(&leaf), addr.to_string());
    wait_peer_state(&root, "connected");

    let reply = caller.call(json!({"op":"status","machine":"leaf"}));
    assert!(
        reply["ok"] == true,
        "replacement must uniquely route by name: {reply}"
    );
    assert!(caller.ok(json!({"op":"status","machine":new}))["report"].is_object());
    let retired = caller.call(json!({"op":"status","machine":old}));
    assert!(retired.to_string().contains("unknown machine"), "{retired}");
    let mesh = daemon_status(&root)["mesh"].clone();
    assert_eq!(mesh["liveGenerations"], 1, "{mesh}");
    assert_eq!(mesh["liveSockets"], 1, "{mesh}");
    assert_eq!(mesh["meshLinks"], 1, "{mesh}");
}

/// Regression: an identity-stamp restart must tear down active link state, not only its TCP task.
#[test]
fn mesh_revoking_an_active_device_closes_its_socket() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    let bind = reserve_addr();
    let addr = bind.local_addr().unwrap().to_string();
    configure_mesh(&root, &format!("[mesh]\nlisten = '{addr}'\n"));
    configure_mesh(
        &leaf,
        &format!("[mesh]\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    root.start();
    assert_eq!(wait_listening(&root), addr);
    leaf.start();
    wait_peer_state(&root, "connected-inbound");
    let leaf_id = local_identity(&leaf);
    let leaf_fp = fingerprint(leaf_id.device_spki());

    revoke(&mesh_home(&root), Some(&leaf_fp), None).unwrap();

    let deadline = root.deadline(Duration::from_secs(15));
    loop {
        let status = daemon_status(&root);
        if status["mesh"]["liveSockets"] == 0
            && status["mesh"]["listener"] == format!("listening {addr}")
        {
            break;
        }
        assert!(
            deadline.alive(),
            "revoked active link retained its socket or root did not rebind: root={status} leaf={}",
            daemon_status(&leaf)
        );
        root.tick_within(&deadline);
        leaf.tick_within(&deadline);
    }
    assert!(dial_on(&mesh_rt(), leaf_id, &addr, 0).is_err());
    wait_root_handshake_log(&root, "inbound handshake: Revoked");
    assert!(no_connected_link(&root), "{}", daemon_status(&root));
}

#[test]
fn mesh_revoked_device_is_omitted_from_later_bundles() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    let stranger = Fixture::new();
    connect_listed_pair(&mut root, &mut leaf);
    wait_member(&leaf);
    let MeshIdentity::Ready(leaf_id) = load_mesh(&leaf.root.join("state/mesh")) else {
        panic!("leaf identity");
    };
    let leaf_fp = fingerprint(leaf_id.device.spki());
    let encoded = test_b64(leaf_id.presentation.as_bytes());
    // Apply external changes while the listener is down so its first dial
    // cannot race the stamp-driven reload of an ephemeral listener.
    leaf.stop();
    root.stop();
    revoke(&mesh_home(&root), Some(&leaf_fp), None).unwrap();
    join_from(&root, &stranger, "stranger");
    root.start();
    let addr = wait_listening(&root);
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local_identity(&stranger), &addr, 0).unwrap();
    let mut saw_non_revoked_member = false;
    let stranger_fp = fingerprint(ready_mesh(&stranger).device.spki());
    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let Ok(Ok(text)) = tokio::time::timeout(left, established.read_text()).await else {
                break;
            };
            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            if value["type"] != "credential_bundle" {
                continue;
            }
            let issued = load_issued(&root.root.join("state/mesh"));
            let expected = test_b64(issued.get(&stranger_fp).expect("new member's credential"));
            for entry in value["credentials"].as_array().unwrap() {
                let b64 = entry.as_str().unwrap();
                assert_ne!(b64, encoded, "revoked leaf still in a credential bundle");
                saw_non_revoked_member |= b64 == expected;
            }
            if saw_non_revoked_member {
                break;
            }
        }
    });
    assert!(
        saw_non_revoked_member,
        "no bundle advertising the newly issued member"
    );
}

#[test]
fn mesh_presentation_for_another_member_does_not_extend_this_link() {
    use pi_famulus::intercom::mesh::identity::{install_own_member, RootAuthority};
    let mut root = Fixture::new();
    let a = Fixture::new();
    let mut b = Fixture::new();
    provision_root(&root, "rooty");
    fs::create_dir_all(a.root.join("state")).unwrap();
    let token = invite(&mesh_home(&root), Some("1ms"), false, 0)
        .unwrap()
        .stdout;
    join(&mesh_home(&a), &token, Some("a"), 0).unwrap();
    let first = ready_mesh(&a);
    let member_ttl = 1_000;
    // A redeemed First now gets the Member's signed expiry. Give A a genuinely
    // short Member lease so this test still isolates the foreign presentation.
    let member = RootAuthority::load(&root.root.join("state/mesh"))
        .unwrap()
        .admit_first(
            first.presentation.as_bytes(),
            first.device.spki(),
            0,
            member_ttl,
        )
        .unwrap();
    install_own_member(
        &first.dir,
        &first.root_spki,
        first.device.spki(),
        member.as_bytes(),
        0,
        0,
    )
    .unwrap();
    assert_eq!(ready_mesh(&a).not_after, member_ttl);
    join_from(&root, &b, "b");
    redeem_member(&root, &b);
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local_identity(&a), &addr, 0).unwrap();
    configure_mesh(
        &b,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    b.start();
    wait_peer_state(&b, "connected");
    wait_member(&b);
    let MeshIdentity::Ready(b_id) = load_mesh(&b.root.join("state/mesh")) else {
        panic!("b identity");
    };
    let deadline = root.deadline(Duration::from_secs(8));
    loop {
        if daemon_status(&root)["mesh"]["liveSockets"] == 2 {
            break;
        }
        assert!(
            deadline.alive(),
            "A never admitted: {}",
            daemon_status(&root)
        );
        root.tick_within(&deadline);
    }
    rt.block_on(async {
        established
            .send_text(&format!(
                r#"{{"type":"presentation","v":1,"presentation":"{}"}}"#,
                test_b64(b_id.presentation.as_bytes())
            ))
            .await
            .unwrap();
    });
    let after_a_expires = member_ttl + 5 * 60 * 1000 + 2_000;
    let mut advanced = 0;
    while advanced < after_a_expires {
        let step = 10_000.min(after_a_expires - advanced);
        super::common::clock_request(
            &root.root.join("manager"),
            json!({"type":"clock_advance","ms":step}),
        );
        rt.block_on(async {
            established.respond_pings().await;
        });
        advanced += step;
    }
    let sockets = daemon_status(&root)["mesh"]["liveSockets"]
        .as_u64()
        .unwrap_or(0);
    assert_eq!(
        sockets,
        1,
        "foreign Member presentation extended A past its own not_after+skew: {}",
        daemon_status(&root)
    );
}

#[test]
fn mesh_expired_first_is_refused_at_the_root() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let jump = 26 * 3_600_000;
    super::common::clock_request(
        &root.root.join("manager"),
        json!({"type":"clock_advance","ms":jump}),
    );
    let local = local_identity(&leaf);
    let err = dial_on(&mesh_rt(), local, &addr, jump);
    assert!(err.is_err(), "expired First was admitted");
}

#[test]
fn mesh_expired_member_still_dials() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    connect_listed_pair(&mut root, &mut leaf);
    wait_member(&leaf);
    let jump = 7 * 86_400_000 + 5 * 60_000 + 2_000;
    super::common::clock_request(
        &leaf.root.join("manager"),
        json!({"type":"clock_advance","ms":jump}),
    );
    let deadline = leaf.deadline(Duration::from_secs(15));
    loop {
        let status = daemon_status(&leaf);
        let peers = status["mesh"]["peers"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let dialing = peers.iter().any(|peer| {
            let state = peer["state"].as_str().unwrap_or("");
            state.contains("connect") || state.contains("backoff") || state.contains("renew")
        });
        if status["mesh"]["state"] == "active" && dialing {
            return;
        }
        assert!(deadline.alive(), "expired member stopped dialing: {status}");
        leaf.tick_within(&deadline);
        root.tick_within(&deadline);
    }
}

#[test]
fn mesh_offline_at_renewal_tick_is_pushed_on_reconnect() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    let bind_root = reserve_addr();
    let bind_leaf = reserve_addr();
    let addr_root = bind_root.local_addr().unwrap().to_string();
    let addr_leaf = bind_leaf.local_addr().unwrap().to_string();
    configure_mesh(
        &root,
        &format!("[mesh]\nlisten = '{addr_root}'\n[[mesh.peers]]\naddress = '{addr_leaf}'\n"),
    );
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '{addr_leaf}'\n[[mesh.peers]]\naddress = '{addr_root}'\n"),
    );
    root.start();
    leaf.start();
    wait_peer_state(&root, "connected");
    wait_peer_state(&leaf, "connected");
    wait_member(&leaf);
    let MeshIdentity::Ready(before) = load_mesh(&leaf.root.join("state/mesh")) else {
        panic!("leaf identity");
    };
    leaf.stop();
    let jump = 3 * 86_400_000 + 12 * 3_600_000 + 90_000;
    super::common::clock_request(
        &root.root.join("manager"),
        json!({"type":"clock_advance","ms":jump}),
    );
    let start_ms = jump.to_string();
    leaf.start_with(&[], &[("PI_FAMULUS_TEST_CLOCK_START_MS", &start_ms)]);
    let deadline = leaf.deadline(Duration::from_secs(10));
    loop {
        if let MeshIdentity::Ready(loaded) = load_mesh(&leaf.root.join("state/mesh")) {
            if loaded.not_after > before.not_after {
                return;
            }
        }
        assert!(
            deadline.alive(),
            "due credential was not pushed on reconnect leaf={} root={}",
            daemon_status(&leaf),
            daemon_status(&root)
        );
        leaf.tick_within(&deadline);
        root.tick_within(&deadline);
    }
}

#[test]
fn mesh_peer_sessions_appear_when_the_link_is_up() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    connect_listed_pair(&mut root, &mut leaf);
    let _root_peer = root.plugin("root-session", "idle");
    let _leaf_peer = leaf.plugin("leaf-session", "idle");
    root.let_pass(500);
    leaf.let_pass(500);
    wait_listed(&leaf, "pi/root-session");
    wait_listed(&root, "pi/leaf-session");
    let row = leaf
        .sessions()
        .into_iter()
        .find(|row| row["id"] == "pi/root-session")
        .unwrap();
    assert_eq!(row["machine_id"], "rooty", "{row}");
    assert!(
        row.get("pid").is_none() || row["pid"].is_null(),
        "published pid leaked: {row}"
    );
    assert!(
        row.as_object()
            .unwrap()
            .keys()
            .all(|key| !key.starts_with('_')),
        "internal field leaked: {row}"
    );
}

#[test]
fn mesh_idle_subscribe_notifies_when_the_peer_session_is_idle() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    connect_listed_pair(&mut root, &mut leaf);
    let mut target = root.plugin("root-session", "busy");
    let mut watcher = leaf.plugin("watcher", "busy");
    root.let_pass(500);
    leaf.let_pass(500);
    wait_listed(&leaf, "pi/root-session");
    wait_member(&leaf);
    let wrong = watcher.call(json!({"op":"subscribe_idle","to":"pi/root-session@root"}));
    assert_ne!(wrong["ok"], true, "wrong label admitted a watch: {wrong}");
    let subscribed = watcher.ok(json!({"op":"subscribe_idle","to":"pi/root-session@rooty"}));
    assert_eq!(subscribed["status"], "subscribed", "{subscribed}");
    let id = subscribed["subscription_id"].as_str().unwrap().to_string();
    target.register("root-session", "idle", &["read_receipts", "idle_state_v1"]);
    root.let_pass(IDLE_SETTLED_MS);
    leaf.let_pass(IDLE_SETTLED_MS);
    let notice = watcher.event_stepping(&leaf, "idle_notice", 5_000);
    assert_eq!(notice["subscription_id"], id, "{notice}");
    assert_eq!(notice["status"], "idle", "{notice}");
    assert_eq!(notice["from"], "pi/root-session", "{notice}");
}

#[test]
fn mesh_idle_watch_survives_link_drop_and_notices_keep_subscription_id() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    connect_listed_pair(&mut root, &mut leaf);
    let mut target = root.plugin("root-session", "busy");
    let mut watcher = leaf.plugin("watcher", "busy");
    wait_member(&leaf);
    root.let_pass(500);
    leaf.let_pass(500);
    wait_listed_on(&leaf, "pi/root-session", &[&root]);
    let subscribed = watcher.ok(json!({"op":"subscribe_idle","to":"pi/root-session"}));
    assert_eq!(subscribed["status"], "subscribed", "{subscribed}");
    let id = subscribed["subscription_id"].as_str().unwrap().to_string();
    let addr = wait_listening(&root);
    let rt = mesh_rt();
    let established = dial_on(&rt, local_identity(&leaf), &addr, 0).unwrap();
    drop(established);
    drop(rt);
    root.let_pass(500);
    leaf.let_pass(500);
    assert_eq!(
        leaf.connect()
            .ok(json!({"op":"idle_status","subscription_id":id}))["status"],
        "subscribed",
        "replacing the mesh generation must not terminate an acked watch"
    );
    wait_peer_state(&leaf, "connected");
    target.register("root-session", "idle", &["read_receipts", "idle_state_v1"]);
    root.let_pass(IDLE_SETTLED_MS);
    leaf.let_pass(IDLE_SETTLED_MS);
    let notice = watcher.event_stepping(&leaf, "idle_notice", 8_000);
    assert_eq!(notice["subscription_id"], id, "{notice}");
    assert_eq!(notice["status"], "idle", "{notice}");
}

#[test]
fn mesh_native_idle_refresh_cancels_previous_watch_and_only_notifies_latest() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    connect_listed_pair(&mut root, &mut leaf);
    let native = super::native::ClaudePeer::new(&leaf);
    let mut target = root.plugin("root-session", "busy");
    wait_listed(&leaf, "claude/native-fixture");
    wait_member(&leaf);
    root.let_pass(500);
    leaf.let_pass(500);
    wait_listed_on(&leaf, "pi/root-session", &[&root]);
    let alias = super::native::alias_record(&leaf, "pi/root-session");
    let socket = alias["messagingSocketPath"].as_str().unwrap().to_string();
    let first = "223bfe8d-0039-4cbd-b1f9-a892a2773d35";
    let latest = "223bfe8d-0039-4cbd-b1f9-a892a2773d36";
    let subscribe = |id: &str| {
        native.send_control(
            &socket,
            json!({
                "type":"control",
                "action":"notify_when_idle",
                "from":format!("uds:{}", native.path.display()),
                "msg_id":id
            }),
        );
    };
    subscribe(first);
    wait_idle_record(&root, first, "subscribed");
    leaf.let_pass(1_000);
    root.let_pass(1_000);
    native.no_frame();
    subscribe(latest);
    // The target's daemon holds the latest watch, and no longer the first,
    // before the target goes idle.
    wait_idle_record(&root, latest, "subscribed");
    wait_idle_record(&root, first, "unavailable");
    wait_idle_record(&leaf, first, "cancelled");
    leaf.let_pass(1_000);
    root.let_pass(1_000);
    native.no_frame();
    target.register("root-session", "idle", &["read_receipts", "idle_state_v1"]);
    root.let_pass(IDLE_SETTLED_MS);
    leaf.let_pass(IDLE_SETTLED_MS);
    let result = native.frame_stepping(&leaf);
    assert_eq!(result["action"], "peer_idle_notice", "{result}");
    assert_eq!(result["orig_msg_id"], latest, "{result}");
    assert_eq!(result["state"], "idle", "{result}");
}

#[test]
fn mesh_idle_notice_before_ack_keeps_terminal_state_and_exact_subscription() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let local = local_identity(&leaf);
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local, &addr, 0).unwrap();
    rt.block_on(async {
        established
            .send_text(
                r#"{"type":"snapshot","sessions":[{"id":"pi/dest","name":"dest","harness":"pi","status":"busy","notify_idle":true}]}"#,
            )
            .await
            .unwrap();
    });
    root.let_pass(500);
    wait_listed(&root, "pi/dest");
    let mut watcher = root.plugin("watcher", "busy");
    let (tx, rx) = std::sync::mpsc::channel();
    let send_thread = std::thread::spawn(move || {
        let reply = watcher.ok(json!({"op":"subscribe_idle","to":"pi/dest"}));
        let _ = tx.send(reply);
    });
    let subscribe = rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let text = tokio::time::timeout(left, established.read_text())
                .await
                .expect("idle_subscribe never arrived")
                .unwrap();
            let value: Value = serde_json::from_str(&text).unwrap();
            if value["type"] == "idle_subscribe" {
                return value;
            }
        }
    });
    let sub_id = subscribe["subscription_id"].as_str().unwrap().to_string();
    let rpc_id = subscribe["id"].as_str().unwrap().to_string();
    rt.block_on(async {
        established
            .send_text(&format!(
                r#"{{"type":"idle_notice","id":"early","subscription_id":"{sub_id}","watcher":"pi/watcher","from":"pi/dest","status":"idle"}}"#
            ))
            .await
            .unwrap();
        established
            .send_text(&format!(
                r#"{{"type":"idle_subscribe","id":"{rpc_id}","rpc_reply":true,"subscription_id":"{sub_id}","status":"subscribed"}}"#
            ))
            .await
            .unwrap();
    });
    let subscribed = rx
        .recv_timeout(Duration::from_secs(8))
        .expect("subscribe hung");
    send_thread.join().unwrap();
    assert_eq!(subscribed["status"], "idle", "{subscribed}");
    assert_eq!(subscribed["subscription_id"], sub_id, "{subscribed}");
}

#[test]
fn mesh_idle_mismatched_origin_target_watcher_or_uuid_never_consumes_the_watch() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    connect_listed_pair(&mut root, &mut leaf);
    let _target = root.plugin("root-session", "busy");
    let mut watcher = leaf.plugin("watcher", "busy");
    root.let_pass(500);
    leaf.let_pass(500);
    wait_listed_on(&leaf, "pi/root-session", &[&root]);
    wait_member(&leaf);
    let subscribed = watcher.ok(json!({"op":"subscribe_idle","to":"pi/root-session"}));
    assert_eq!(subscribed["status"], "subscribed", "{subscribed}");
    let id = subscribed["subscription_id"].as_str().unwrap().to_string();
    let addr = wait_listening(&root);
    let spoof = Fixture::new();
    join_from(&root, &spoof, "spoof");
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local_identity(&spoof), &addr, 0).unwrap();
    rt.block_on(async {
        for (from, watcher_id, sub) in [
            ("pi/wrong", "pi/watcher", id.as_str()),
            ("pi/root-session", "pi/other", id.as_str()),
            ("pi/root-session", "pi/watcher", "00000000-0000-4000-8000-000000000000"),
        ] {
            established
                .send_text(&format!(
                    r#"{{"type":"idle_notice","subscription_id":"{sub}","watcher":"{watcher_id}","from":"{from}","status":"idle"}}"#
                ))
                .await
                .unwrap();
        }
    });
    leaf.let_pass(500);
    watcher.no_event();
    assert_eq!(
        leaf.connect()
            .ok(json!({"op":"idle_status","subscription_id":id}))["status"],
        "subscribed"
    );
}

#[test]
fn mesh_idle_cancel_stops_notices_for_that_subscription() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    connect_listed_pair(&mut root, &mut leaf);
    let mut target = root.plugin("root-session", "busy");
    let mut watcher = leaf.plugin("watcher", "busy");
    root.let_pass(500);
    leaf.let_pass(500);
    wait_listed_on(&leaf, "pi/root-session", &[&root]);
    wait_member(&leaf);
    let subscribed = watcher.ok(json!({"op":"subscribe_idle","to":"pi/root-session"}));
    let id = subscribed["subscription_id"].as_str().unwrap().to_string();
    watcher.ok(json!({"op":"unregister"}));
    target.register("root-session", "idle", &["read_receipts", "idle_state_v1"]);
    root.let_pass(IDLE_SETTLED_MS);
    leaf.let_pass(IDLE_SETTLED_MS);
    let mut other = leaf.plugin("other", "busy");
    other.quiet_for(&leaf, IDLE_QUIET_MS);
    assert_ne!(
        leaf.connect()
            .ok(json!({"op":"idle_status","subscription_id":id}))["status"],
        "subscribed"
    );
}

#[test]
fn mesh_idle_policy_refuses_before_any_subscription_bytes() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    configure_mesh(
        &leaf,
        &format!("remote_messages = 'refuse'\n[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    leaf.start();
    wait_peer_state(&leaf, "connected");
    wait_member(&leaf);
    let _target = root.plugin("root-session", "idle");
    let mut watcher = leaf.plugin("watcher", "busy");
    root.let_pass(500);
    leaf.let_pass(500);
    wait_listed_on(&leaf, "pi/root-session", &[&root]);
    watcher.reject(
        json!({"op":"subscribe_idle","to":"pi/root-session"}),
        "refuse",
    );
}

#[test]
fn mesh_webhook_row_with_unsigned_plaintext_marker_is_dropped() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local_identity(&leaf), &addr, 0).unwrap();
    rt.block_on(async {
        established
            .send_text(
                r#"{"type":"snapshot","sessions":[{"id":"webhook/hook","name":"hook","harness":"webhook","status":"idle","plaintext":true}]}"#,
            )
            .await
            .unwrap();
    });
    root.let_pass(500);
    assert!(
        root.sessions()
            .iter()
            .all(|row| row["id"] != "webhook/hook"),
        "unsigned webhook row listed: {:?}",
        root.sessions()
    );
}

#[test]
fn mesh_local_webhook_row_is_listed_with_plaintext_marker() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(
        &root,
        "[[endpoint]]\nname = 'hook'\nurl = 'http://127.0.0.1:9'\n[mesh]\nlisten = '127.0.0.1:0'\n",
    );
    root.start();
    let addr = wait_listening(&root);
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    leaf.start();
    wait_peer_state(&leaf, "connected");
    wait_member(&leaf);
    root.let_pass(500);
    leaf.let_pass(500);
    wait_listed(&leaf, "webhook/hook");
    let row = leaf
        .sessions()
        .into_iter()
        .find(|row| row["id"] == "webhook/hook")
        .unwrap();
    assert_eq!(row["plaintext"], true, "{row}");
    assert_eq!(row["machine_id"], "rooty", "{row}");
    assert_eq!(row["harness"], "webhook", "{row}");
}

fn serve_one_http() -> (String, std::sync::mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let _ = tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        }
    });
    (format!("http://{addr}"), rx)
}

#[test]
fn mesh_send_to_peer_webhook_posts_on_the_host_and_marks_last_hop() {
    let (url, rx) = serve_one_http();
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(
        &root,
        &format!("[[endpoint]]\nname = 'hook'\nurl = '{url}'\nsecret = 'host-secret'\n[mesh]\nlisten = '127.0.0.1:0'\n"),
    );
    root.start();
    let addr = wait_listening(&root);
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    leaf.start();
    wait_peer_state(&leaf, "connected");
    wait_member(&leaf);
    root.let_pass(500);
    leaf.let_pass(500);
    wait_listed(&leaf, "webhook/hook");
    let mut sender = leaf.plugin("sender", "idle");
    let sent = sender.ok(json!({
        "op": "send",
        "to": "webhook/hook@rooty",
        "body": "from-leaf",
        "url": "http://127.0.0.1:1/evil",
        "secret": "attacker"
    }));
    assert_eq!(sent["status"], "accepted", "{sent}");
    assert_eq!(sent["last_hop"], "unencrypted", "{sent}");
    let posted = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("host never POSTed");
    assert!(posted.contains("from-leaf"), "{posted}");
    assert!(!posted.contains("attacker"), "{posted}");
    assert!(!posted.contains("127.0.0.1:1/evil"), "{posted}");
    let receipt = sender.event("receipt");
    assert_eq!(receipt["message_id"], sent["message_id"], "{receipt}");
    assert_eq!(receipt["status"], "delivered", "{receipt}");
}

#[test]
fn mesh_bare_webhook_name_stays_local_and_label_reaches_the_peer() {
    let (root_url, root_rx) = serve_one_http();
    let (leaf_url, leaf_rx) = serve_one_http();
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(
        &root,
        &format!(
            "[[endpoint]]\nname = 'hook'\nurl = '{root_url}'\n[mesh]\nlisten = '127.0.0.1:0'\n"
        ),
    );
    root.start();
    let addr = wait_listening(&root);
    configure_mesh(
        &leaf,
        &format!("[[endpoint]]\nname = 'hook'\nurl = '{leaf_url}'\n[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    leaf.start();
    wait_peer_state(&leaf, "connected");
    wait_member(&leaf);
    root.let_pass(500);
    leaf.let_pass(500);
    wait_listed(&leaf, "webhook/hook");
    let mut sender = leaf.plugin("sender", "idle");
    let local = sender.ok(json!({"op":"send","to":"webhook/hook","body":"local-hop"}));
    assert_eq!(local["status"], "delivered", "{local}");
    let local_post = leaf_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("local POST");
    assert!(local_post.contains("local-hop"), "{local_post}");
    let remote = sender.ok(json!({"op":"send","to":"webhook/hook@rooty","body":"peer-hop"}));
    assert_eq!(remote["status"], "accepted", "{remote}");
    assert_eq!(remote["last_hop"], "unencrypted", "{remote}");
    let remote_post = root_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("peer POST");
    assert!(remote_post.contains("peer-hop"), "{remote_post}");
}

#[test]
fn mesh_remote_status_redacts_token_and_key_material() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    connect_listed_pair(&mut root, &mut leaf);
    wait_member(&leaf);
    let reply = leaf.connect().ok(json!({"op":"status","machine":"rooty"}));
    let report = &reply["report"];
    assert!(report.is_object(), "{reply}");
    assert!(
        report
            .get("mcp_token_file")
            .is_none_or(|v| v.as_str() == Some("")),
        "mcp token path leaked: {report}"
    );
    if let Some(fields) = report.as_object() {
        for (key, value) in fields {
            let lower = key.to_ascii_lowercase();
            assert!(
                !(lower.contains("presentation")
                    || lower.contains("pk8")
                    || lower.contains("credential")),
                "key material leaked as {key}: {value}"
            );
        }
    }
}

fn hang_http() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            std::thread::sleep(Duration::from_secs(120));
            drop(stream);
        }
    });
    format!("http://{addr}")
}

#[test]
fn mesh_hung_webhook_post_does_not_stall_status_or_ping() {
    let url = hang_http();
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(
        &root,
        &format!("[[endpoint]]\nname = 'hook'\nurl = '{url}'\n[mesh]\nlisten = '127.0.0.1:0'\n"),
    );
    root.start();
    let addr = wait_listening(&root);
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local_identity(&leaf), &addr, 0).unwrap();
    root.let_pass(500);
    rt.block_on(async {
        established
            .send_text(
                r#"{"type":"send","id":"hung","message_id":"hung-mid","to":"webhook/hook","body":"stall"}"#,
            )
            .await
            .unwrap();
        established.send_ping().await.expect("ping stalled behind webhook POST");
        established
            .send_text(r#"{"type":"status","id":"status-1"}"#)
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let text = tokio::time::timeout(left, established.read_text())
                .await
                .expect("status stalled behind webhook POST")
                .unwrap();
            let value: Value = serde_json::from_str(&text).unwrap();
            if value["id"] == "status-1" {
                assert_eq!(value["type"], "status", "{value}");
                assert!(value["report"].is_object(), "{value}");
                break;
            }
        }
    });
    assert_eq!(daemon_status(&root)["mesh"]["liveSockets"], 1);
}

#[test]
fn mesh_idle_notice_while_link_is_down_is_delivered_after_reconnect() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    connect_listed_pair(&mut root, &mut leaf);
    let mut target = root.plugin("root-session", "busy");
    let mut watcher = leaf.plugin("watcher", "busy");
    wait_member(&leaf);
    root.let_pass(500);
    leaf.let_pass(500);
    wait_listed_on(&leaf, "pi/root-session", &[&root]);
    let subscribed = watcher.ok(json!({"op":"subscribe_idle","to":"pi/root-session"}));
    assert_eq!(subscribed["status"], "subscribed", "{subscribed}");
    let id = subscribed["subscription_id"].as_str().unwrap().to_string();
    let addr = wait_listening(&root);
    let rt = mesh_rt();
    let established = dial_on(&rt, local_identity(&leaf), &addr, 0).unwrap();
    let leaf_pid = daemon_status(&leaf)["pid"].as_i64().unwrap() as i32;
    unsafe { libc::kill(leaf_pid, libc::SIGSTOP) };
    drop(established);
    drop(rt);
    let dropped = Instant::now() + Duration::from_millis(500);
    while Instant::now() < dropped {
        if daemon_status(&root)["mesh"]["liveSockets"] == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        daemon_status(&root)["mesh"]["liveSockets"],
        0,
        "target still had a writer: {}",
        daemon_status(&root)
    );
    target.register("root-session", "idle", &["read_receipts", "idle_state_v1"]);
    root.let_pass(IDLE_SETTLED_MS);
    assert_eq!(
        daemon_status(&root)["mesh"]["liveSockets"],
        0,
        "watcher resumed before complete_idle: {}",
        daemon_status(&root)
    );
    unsafe { libc::kill(leaf_pid, libc::SIGCONT) };
    wait_peer_state(&leaf, "connected");
    root.let_pass(IDLE_SETTLED_MS);
    leaf.let_pass(IDLE_SETTLED_MS);
    let notice = watcher.event_stepping(&leaf, "idle_notice", 8_000);
    assert_eq!(notice["subscription_id"], id, "{notice}");
    assert_eq!(notice["status"], "idle", "{notice}");
}

#[test]
fn mesh_idle_notice_wrong_target_never_consumes_the_watch() {
    mesh_idle_notice_mismatch("pi/wrong", "pi/watcher", None);
}

#[test]
fn mesh_idle_notice_wrong_watcher_never_consumes_the_watch() {
    mesh_idle_notice_mismatch("pi/root-session", "pi/other", None);
}

#[test]
fn mesh_idle_notice_wrong_uuid_never_consumes_the_watch() {
    mesh_idle_notice_mismatch(
        "pi/root-session",
        "pi/watcher",
        Some("00000000-0000-4000-8000-000000000000"),
    );
}

fn mesh_idle_notice_mismatch(from: &str, watcher_id: &str, sub: Option<&str>) {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    connect_listed_pair(&mut root, &mut leaf);
    let _target = root.plugin("root-session", "busy");
    let mut watcher = leaf.plugin("watcher", "busy");
    root.let_pass(500);
    leaf.let_pass(500);
    wait_listed_on(&leaf, "pi/root-session", &[&root]);
    wait_member(&leaf);
    let subscribed = watcher.ok(json!({"op":"subscribe_idle","to":"pi/root-session"}));
    let id = subscribed["subscription_id"].as_str().unwrap().to_string();
    let addr = wait_listening(&root);
    let spoof = Fixture::new();
    join_from(&root, &spoof, "spoof");
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local_identity(&spoof), &addr, 0).unwrap();
    let sub = sub.unwrap_or(&id);
    rt.block_on(async {
        established
            .send_text(&format!(
                r#"{{"type":"idle_notice","subscription_id":"{sub}","watcher":"{watcher_id}","from":"{from}","status":"idle"}}"#
            ))
            .await
            .unwrap();
    });
    leaf.let_pass(500);
    watcher.no_event();
    assert_eq!(
        leaf.connect()
            .ok(json!({"op":"idle_status","subscription_id":id}))["status"],
        "subscribed"
    );
}

/// The daemon log lines about idle notices that answer no watch.
fn unwatched_notice_lines(fixture: &Fixture) -> Vec<String> {
    fixture
        .manager_log()
        .lines()
        .filter(|line| line.contains("matches no watch"))
        .map(str::to_string)
        .collect()
}

/// An idle notice that answers no watch is dropped. The peer chooses the id
/// it carries and how often it sends one, so the daemon says so in its
/// rate-limited log for peers: one line for a burst, with the peer's label
/// and the id escaped and cut, and nothing else of the frame.
#[test]
fn mesh_idle_notice_that_matches_no_watch_is_logged_once_per_burst_with_an_escaped_id() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local_identity(&leaf), &addr, 0).unwrap();
    assert!(unwatched_notice_lines(&root).is_empty());

    let notice = |subscription: &str, rpc: Option<&str>| {
        let mut frame = json!({
            "type":"idle_notice","subscription_id":subscription,"watcher":"pi/watcher",
            "from":"pi/dest","status":"idle","body":"TEXT-THAT-MUST-NOT-BE-LOGGED",
        });
        if let Some(rpc) = rpc {
            frame["id"] = json!(rpc);
        }
        frame.to_string()
    };
    // The link handles a peer's idle frames in order, so the answer to the
    // last one of a burst means the daemon has handled all of it.
    let mut burst = |first: &str, last: &str| {
        rt.block_on(async {
            established.send_text(&notice(first, None)).await.unwrap();
            for n in 0..30 {
                established
                    .send_text(&notice(&format!("flood-{n}"), None))
                    .await
                    .unwrap();
            }
            established
                .send_text(&notice("the-last-one", Some(last)))
                .await
                .unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
            loop {
                let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                let text = tokio::time::timeout(left, established.read_text())
                    .await
                    .expect("the last notice of the burst was never answered")
                    .unwrap();
                let reply: Value = serde_json::from_str(&text).unwrap();
                if reply["id"] == last {
                    assert_eq!(reply["type"], "error", "{reply}");
                    return;
                }
            }
        });
    };

    // An id with a line break and a quote in it cannot add or forge a line.
    burst("first\n\"forged\" line", "burst-1");
    assert_eq!(
        unwatched_notice_lines(&root),
        [r#"intercom mesh: "leaf": idle notice "first\"forged\" line" matches no watch"#]
    );

    // Past the log limit the next burst gets its own line, and an id of any
    // length is cut to 64 characters.
    root.let_pass(10_000);
    burst(&"x".repeat(300), "burst-2");
    let lines = unwatched_notice_lines(&root);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(
        lines[1],
        format!(
            r#"intercom mesh: "leaf": idle notice "{}" matches no watch"#,
            "x".repeat(64)
        )
    );
    let log = root.manager_log();
    assert!(!log.contains("TEXT-THAT-MUST-NOT-BE-LOGGED"), "{log}");
    assert!(!log.contains("flood-"), "{log}");
}

#[test]
fn mesh_idle_notice_from_a_third_member_never_consumes_the_ab_watch() {
    mesh_third_member_idle_frame("idle_notice");
}

#[test]
fn mesh_idle_cancel_from_a_third_member_never_consumes_the_ab_watch() {
    mesh_third_member_idle_frame("idle_cancel");
}

fn mesh_third_member_idle_frame(kind: &str) {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    let spoof = Fixture::new();
    connect_listed_pair(&mut root, &mut leaf);
    let _target = root.plugin("root-session", "busy");
    let mut watcher = leaf.plugin("watcher", "busy");
    wait_member(&leaf);
    root.let_pass(500);
    leaf.let_pass(500);
    wait_listed_on(&leaf, "pi/root-session", &[&root]);
    join_from(&root, &spoof, "spoof");
    let subscribed = watcher.ok(json!({"op":"subscribe_idle","to":"pi/root-session"}));
    let id = subscribed["subscription_id"].as_str().unwrap().to_string();
    let addr = wait_listening(&root);
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local_identity(&spoof), &addr, 0).unwrap();
    rt.block_on(async {
        established
            .send_text(&format!(
                r#"{{"type":"{kind}","id":"c1","subscription_id":"{id}","watcher":"pi/watcher","from":"pi/root-session","session_id":"pi/root-session","status":"idle"}}"#
            ))
            .await
            .unwrap();
    });
    leaf.let_pass(500);
    watcher.no_event();
    assert_eq!(
        leaf.connect()
            .ok(json!({"op":"idle_status","subscription_id":id}))["status"],
        "subscribed",
        "{kind} from a third member completed the A-B watch"
    );
}

#[test]
fn mesh_idle_notice_on_the_watch_link_with_wrong_target_never_consumes() {
    mesh_idle_notice_on_watch_link("pi/wrong", "pi/watcher");
}

#[test]
fn mesh_idle_notice_on_the_watch_link_with_wrong_watcher_never_consumes() {
    mesh_idle_notice_on_watch_link("pi/root-session", "pi/other");
}

fn mesh_idle_notice_on_watch_link(from: &str, watcher_id: &str) {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let _target = root.plugin("root-session", "busy");
    root.let_pass(500);
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local_identity(&leaf), &addr, 0).unwrap();
    rt.block_on(async {
        established
            .send_text(
                r#"{"type":"snapshot","sessions":[{"id":"pi/dest","name":"dest","harness":"pi","status":"busy","notify_idle":true}]}"#,
            )
            .await
            .unwrap();
    });
    root.let_pass(500);
    wait_listed(&root, "pi/dest");
    let watcher = root.plugin("watcher", "busy");
    let (tx, rx) = std::sync::mpsc::channel();
    let send_thread = std::thread::spawn({
        let mut watcher = watcher;
        move || {
            let reply = watcher.ok(json!({"op":"subscribe_idle","to":"pi/dest"}));
            let _ = tx.send((reply, watcher));
        }
    });
    let subscribe = rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let text = tokio::time::timeout(left, established.read_text())
                .await
                .expect("idle_subscribe never arrived")
                .unwrap();
            let value: Value = serde_json::from_str(&text).unwrap();
            if value["type"] == "idle_subscribe" {
                return value;
            }
        }
    });
    let sub_id = subscribe["subscription_id"].as_str().unwrap().to_string();
    let rpc_id = subscribe["id"].as_str().unwrap().to_string();
    rt.block_on(async {
        established
            .send_text(&format!(
                r#"{{"type":"idle_subscribe","id":"{rpc_id}","rpc_reply":true,"subscription_id":"{sub_id}","status":"subscribed"}}"#
            ))
            .await
            .unwrap();
        established
            .send_text(&format!(
                r#"{{"type":"idle_notice","subscription_id":"{sub_id}","watcher":"{watcher_id}","from":"{from}","status":"idle"}}"#
            ))
            .await
            .unwrap();
    });
    let (subscribed, mut watcher) = rx.recv_timeout(Duration::from_secs(8)).unwrap();
    send_thread.join().unwrap();
    assert_eq!(subscribed["status"], "subscribed", "{subscribed}");
    watcher.no_event();
    assert_eq!(
        root.connect()
            .ok(json!({"op":"idle_status","subscription_id":sub_id}))["status"],
        "subscribed"
    );
}

#[test]
fn mesh_claimed_origin_machine_on_idle_subscribe_is_overwritten_by_tls_fingerprint() {
    let mut root = Fixture::new();
    let a = Fixture::new();
    let b = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &a, "a");
    join_from(&root, &b, "b");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let _target = root.plugin("dest", "busy");
    root.let_pass(500);
    let rt = mesh_rt();
    let mut peer_a = dial_on(&rt, local_identity(&a), &addr, 0).unwrap();
    let mut peer_b = dial_on(&rt, local_identity(&b), &addr, 0).unwrap();
    rt.block_on(async {
        peer_a
            .send_text(
                r#"{"type":"idle_subscribe","id":"sub-a","session_id":"pi/dest","watcher":"pi/watcher","subscription_id":"11111111-1111-4111-8111-111111111111","origin_machine":"shared"}"#,
            )
            .await
            .unwrap();
        let _ = peer_a.read_text().await;
        peer_b
            .send_text(
                r#"{"type":"idle_notice","subscription_id":"11111111-1111-4111-8111-111111111111","watcher":"pi/watcher","from":"pi/dest","status":"idle","origin_machine":"shared"}"#,
            )
            .await
            .unwrap();
        peer_a
            .send_text(r#"{"type":"idle_subscribe","id":"status-a","subscription_id":"11111111-1111-4111-8111-111111111111"}"#)
            .await
            .ok();
    });
    root.let_pass(500);
    let mut watcher = root.plugin("watcher", "busy");
    watcher.no_event();
}

#[test]
fn mesh_claimed_origin_machine_cannot_close_another_peers_workspace() {
    let mut root = Fixture::new();
    let a = Fixture::new();
    let b = Fixture::new();
    let herdr = super::herdr::Herdr::new(&root);
    let herdr_path = herdr.path.to_str().unwrap().to_string();
    provision_root(&root, "rooty");
    join_from(&root, &a, "a");
    join_from(&root, &b, "b");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    let path = root.root.join("client.toml");
    let text = fs::read_to_string(&path)
        .unwrap()
        .replace("local_only = true", "local_only = false");
    fs::write(&path, text).unwrap();
    root.start_with(&[], &[("HERDR_SOCKET_PATH", &herdr_path)]);
    let addr = wait_listening(&root);
    let cwd = root.root.to_str().unwrap().to_string();
    herdr.set_panes(vec![json!({
        "pane_id":"pane-new","workspace_id":"ws-new","cwd":cwd,"agent":"pi","agent_status":"idle",
        "agent_session":{"agent":"pi","kind":"session_id","value":"pi-created"}
    })]);
    let rt = mesh_rt();
    let mut peer_a = dial_on(&rt, local_identity(&a), &addr, 0).unwrap();
    let mut peer_b = dial_on(&rt, local_identity(&b), &addr, 0).unwrap();
    rt.block_on(async {
        peer_a
            .send_text(&format!(
                r#"{{"type":"workspace_create","id":"c1","name":"Project","cwd":"{cwd}","origin_machine":"forged"}}"#
            ))
            .await
            .unwrap();
        let created = loop {
            let text = peer_a.read_text().await.unwrap();
            let value: Value = serde_json::from_str(&text).unwrap();
            if value["id"] == "c1" {
                break value;
            }
        };
        assert_ne!(created["type"], "error", "{created}");
        peer_b
            .send_text(
                r#"{"type":"workspace_close","id":"c2","workspace_id":"ws-new","origin_machine":"forged"}"#,
            )
            .await
            .unwrap();
        let closed = loop {
            let text = peer_b.read_text().await.unwrap();
            let value: Value = serde_json::from_str(&text).unwrap();
            if value["id"] == "c2" {
                break value;
            }
        };
        assert_eq!(closed["type"], "error", "foreign close succeeded: {closed}");
    });
}

#[test]
fn mesh_herdr_remote_messages_refuse_reaches_no_host_bytes() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    let herdr = super::herdr::Herdr::new(&root);
    let herdr_path = herdr.path.to_str().unwrap().to_string();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    let path = root.root.join("client.toml");
    let text = fs::read_to_string(&path)
        .unwrap()
        .replace("local_only = true", "local_only = false");
    fs::write(&path, text).unwrap();
    root.start_with(&[], &[("HERDR_SOCKET_PATH", &herdr_path)]);
    let addr = wait_listening(&root);
    configure_mesh(
        &leaf,
        &format!("remote_messages = 'refuse'\n[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    leaf.start();
    wait_peer_state(&leaf, "connected");
    wait_member(&leaf);
    herdr.drain();
    let mut cli = leaf.connect();
    let reply = cli.call(json!({
        "op":"session_create","name":"Created Pi","cwd":root.root.to_str().unwrap(),"agent":"pi","machine":"rooty","args":["--offline"]
    }));
    assert_ne!(reply["ok"], true, "{reply}");
    let deadline = Instant::now() + Duration::from_millis(400);
    if let Ok(request) = herdr
        .requests
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        panic!("refused herdr op reached the host: {request}");
    }
}

#[test]
fn mesh_host_remote_messages_refuse_rejects_every_remote_operation() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    let herdr = super::herdr::Herdr::new(&root);
    let herdr_path = herdr.path.to_str().unwrap().to_string();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(
        &root,
        "remote_messages = 'refuse'\n[mesh]\nlisten = '127.0.0.1:0'\n",
    );
    let path = root.root.join("client.toml");
    let text = fs::read_to_string(&path)
        .unwrap()
        .replace("local_only = true", "local_only = false");
    fs::write(&path, text).unwrap();
    root.start_with(&[], &[("HERDR_SOCKET_PATH", &herdr_path)]);
    let addr = wait_listening(&root);
    let mut target = root.plugin("target", "idle");
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local_identity(&leaf), &addr, 0).unwrap();
    herdr.drain();
    let cwd = root.root.to_str().unwrap();
    let frames = vec![
        json!({"type":"status","id":"status"}),
        json!({"type":"agent_read","id":"read","session_id":"pi/target"}),
        json!({"type":"agent_wait","id":"wait","session_id":"pi/target"}),
        json!({"type":"workspace_list","id":"workspace-list"}),
        json!({"type":"workspace_create","id":"workspace-create","name":"Project","cwd":cwd}),
        json!({"type":"workspace_close","id":"workspace-close","workspace_id":"ws"}),
        json!({"type":"session_create","id":"session-create","name":"Created Pi","cwd":cwd,"agent":"pi"}),
        json!({"type":"send","id":"deliver","message_id":uuid::Uuid::new_v4().to_string(),
            "to":"pi/target","body":"blocked","reply_to":"pi/leaf"}),
    ];
    rt.block_on(async {
        for frame in frames {
            let id = frame["id"].clone();
            established.send_text(&frame.to_string()).await.unwrap();
            let reply = loop {
                let text = established.read_text().await.unwrap();
                let value: Value = serde_json::from_str(&text).unwrap();
                if value["id"] == id {
                    break value;
                }
            };
            assert_eq!(reply["type"], "error", "{reply}");
            assert_eq!(reply["code"], "refused", "{reply}");
        }
    });
    root.let_pass(500);
    target.no_event();
    let deadline = Instant::now() + Duration::from_millis(400);
    while let Ok(request) = herdr
        .requests
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        let method = request["method"].as_str().unwrap_or("");
        assert!(
            ![
                "agent.read",
                "agent.wait",
                "agent.start",
                "workspace.list",
                "workspace.create",
                "workspace.close",
            ]
            .contains(&method),
            "host refuse still reached Herdr: {request}"
        );
    }
}

#[test]
fn mesh_host_refuses_non_agent_sessions_as_not_a_local_agent() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    let herdr = super::herdr::Herdr::new(&root);
    let herdr_path = herdr.path.to_str().unwrap().to_string();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(
        &root,
        "[[endpoint]]\nname = 'hook'\nurl = 'http://127.0.0.1:9'\n[mesh]\nlisten = '127.0.0.1:0'\n",
    );
    let path = root.root.join("client.toml");
    let text = fs::read_to_string(&path)
        .unwrap()
        .replace("local_only = true", "local_only = false");
    fs::write(&path, text).unwrap();
    root.start_with(&[], &[("HERDR_SOCKET_PATH", &herdr_path)]);
    let addr = wait_listening(&root);
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local_identity(&leaf), &addr, 0).unwrap();
    herdr.drain();
    rt.block_on(async {
        established
            .send_text(
                r#"{"type":"agent_keys","id":"k1","session_id":"webhook/hook","keys":["c"]}"#,
            )
            .await
            .unwrap();
        let reply = loop {
            let text = established.read_text().await.unwrap();
            let value: Value = serde_json::from_str(&text).unwrap();
            if value["id"] == "k1" {
                break value;
            }
        };
        let message = reply["message"].as_str().unwrap_or("");
        assert!(
            message.contains("not a local agent session"),
            "wanted local-agent refusal, got {reply}"
        );
    });
    let deadline = Instant::now() + Duration::from_millis(400);
    while let Ok(request) = herdr
        .requests
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        assert_ne!(
            request["method"], "agent.send_keys",
            "non-agent op reached Herdr: {request}"
        );
    }
}

#[test]
fn mesh_webhook_frame_url_and_secret_are_ignored() {
    let (url, rx) = serve_one_http();
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(
        &root,
        &format!("[[endpoint]]\nname = 'hook'\nurl = '{url}'\nsecret = 'host-secret'\n[mesh]\nlisten = '127.0.0.1:0'\n"),
    );
    root.start();
    let addr = wait_listening(&root);
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local_identity(&leaf), &addr, 0).unwrap();
    root.let_pass(500);
    rt.block_on(async {
        established
            .send_text(
                r#"{"type":"send","id":"s1","message_id":"mid-1","to":"webhook/hook","body":"from-frame","url":"http://127.0.0.1:1/evil","secret":"attacker"}"#,
            )
            .await
            .unwrap();
        let _ = established.read_text().await;
    });
    let posted = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("host never POSTed");
    assert!(posted.contains("from-frame"), "{posted}");
    assert!(!posted.contains("attacker"), "{posted}");
    assert!(!posted.contains("127.0.0.1:1/evil"), "{posted}");
}

#[test]
fn mesh_webhook_replayed_message_id_does_not_post_twice() {
    webhook_replay_case(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n", "delivered");
    webhook_replay_case(
        b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n",
        "dropped",
    );
}

fn webhook_replay_case(response: &'static [u8], expected: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for _ in 0..2 {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let _ = tx.send(String::from_utf8_lossy(&buf[..n]).into_owned());
                let _ = stream.write_all(response);
            }
        }
    });
    let url = format!("http://{addr}");
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(
        &root,
        &format!("[[endpoint]]\nname = 'hook'\nurl = '{url}'\n[mesh]\nlisten = '127.0.0.1:0'\n"),
    );
    root.start();
    let listen = wait_listening(&root);
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local_identity(&leaf), &listen, 0).unwrap();
    root.let_pass(500);
    rt.block_on(async {
        for id in ["s1", "s2"] {
            established
                .send_text(&format!(
                    r#"{{"type":"send","id":"{id}","message_id":"same-mid","to":"webhook/hook","body":"once"}}"#
                ))
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let ack: Value = serde_json::from_str(&established.read_text().await.unwrap()).unwrap();
                    assert_ne!(ack["type"], "receipt", "receipt preceded its ACK: {ack}");
                    if ack["id"] == id {
                        assert_eq!(ack["status"], "accepted", "{ack}");
                        assert_eq!(ack["last_hop"], "unencrypted", "{ack}");
                        break;
                    }
                }
                loop {
                    let receipt: Value = serde_json::from_str(&established.read_text().await.unwrap()).unwrap();
                    if receipt["type"] == "receipt" {
                        assert_eq!(receipt["message_id"], "same-mid", "{receipt}");
                        assert_eq!(receipt["status"], expected, "{receipt}");
                        break;
                    }
                }
            }).await.expect("ordered webhook ACK and receipt");
        }
    });
    let first = rx.recv_timeout(Duration::from_secs(5)).expect("first POST");
    assert!(first.contains("once"), "{first}");
    assert!(
        rx.recv_timeout(Duration::from_millis(400)).is_err(),
        "replay POSTed again"
    );
}

#[test]
fn mesh_webhook_in_flight_survives_link_drop() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (posted, posted_rx) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // The first POST waits until the TLS link is gone, not until the
        // webhook timeout. A second POST would prove the first was lost.
        for attempt in 1..=2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut body = [0; 4096];
            let n = stream.read(&mut body).unwrap();
            posted.send((attempt, n)).unwrap();
            if attempt == 1 {
                let _ = held.recv_timeout(Duration::from_secs(10));
            }
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        }
    });
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    configure_mesh(
        &root,
        &format!(
            "[[endpoint]]\nname = 'hook'\nurl = 'http://{addr}'\n[mesh]\nlisten = '127.0.0.1:0'\n"
        ),
    );
    root.start();
    let listen = wait_listening(&root);
    let rt = mesh_rt();
    let mut first = dial_on(&rt, local_identity(&leaf), &listen, 0).unwrap();
    let request = |id| {
        json!({
            "type":"send","id":id,"message_id":"in-flight","to":"webhook/hook","body":"one POST",
        })
        .to_string()
    };
    let started = Instant::now();
    rt.block_on(async {
        first.send_text(&request("first")).await.unwrap();
        let ack = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let frame: Value = serde_json::from_str(&first.read_text().await.unwrap()).unwrap();
                assert_ne!(
                    frame["type"], "receipt",
                    "receipt preceded the ACK: {frame}"
                );
                if frame["id"] == "first" {
                    break frame;
                }
            }
        })
        .await
        .expect("accepted ACK must arrive while the HTTP response is held");
        assert_eq!(ack["status"], "accepted", "{ack}");
        assert_eq!(ack["last_hop"], "unencrypted", "{ack}");
    });
    assert!(started.elapsed() < Duration::from_secs(15));
    let (attempt, n) = posted_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(attempt, 1);
    assert!(n > 0);
    drop(first);
    wait_peer_state_for(&root, "disconnected", Duration::from_secs(5));

    let mut second = dial_on(&rt, local_identity(&leaf), &listen, 0).unwrap();
    // The replacement snapshot proves its writer is published before the
    // original POST completes. No replay is needed to receive the result.
    rt.block_on(async {
        let snapshot: Value = serde_json::from_str(
            &tokio::time::timeout(Duration::from_secs(3), second.read_text())
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(snapshot["type"], "snapshot", "{snapshot}");
    });
    release.send(()).unwrap();
    rt.block_on(async {
        let receipt = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let frame: Value =
                    serde_json::from_str(&second.read_text().await.unwrap()).unwrap();
                if frame["type"] == "receipt" {
                    break frame;
                }
            }
        })
        .await
        .expect("accepted work lost its final receipt after reconnect");
        assert_eq!(receipt["message_id"], "in-flight", "{receipt}");
        assert_eq!(receipt["from"], "webhook/hook", "{receipt}");
        assert_eq!(receipt["status"], "delivered", "{receipt}");
    });
    assert!(
        posted_rx.recv_timeout(Duration::from_millis(400)).is_err(),
        "accepted webhook posted again"
    );
}

#[test]
fn mesh_remote_status_omits_mcp_token_file_while_mcp_is_running() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(
        &root,
        "mcp_listen = '127.0.0.1:0'\n[mesh]\nlisten = '127.0.0.1:0'\n",
    );
    root.start();
    let addr = wait_listening(&root);
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    leaf.start();
    wait_peer_state(&leaf, "connected");
    wait_member(&leaf);
    let local = daemon_status(&root);
    assert_eq!(local["mcp_status"], "running", "{local}");
    let token_file = local["mcp_token_file"].as_str().unwrap_or_default();
    assert!(
        !token_file.is_empty(),
        "mcp token file missing locally: {local}"
    );
    let reply = leaf.connect().ok(json!({"op":"status","machine":"rooty"}));
    let report = &reply["report"];
    assert!(
        report.get("mcp_token_file").is_none(),
        "mcp token path leaked: {report}"
    );
}

#[test]
fn mesh_unknown_machine_name_is_an_error() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    connect_listed_pair(&mut root, &mut leaf);
    wait_member(&leaf);
    let reply = leaf.connect().call(json!({"op":"status","machine":"typo"}));
    assert_ne!(reply["ok"], true, "typo routed to the only link: {reply}");
}

fn manager_conn(fixture: &Fixture) -> super::common::Conn {
    let stream =
        super::common::Transport::connect(&fixture.root.join("manager")).expect("manager socket");
    let mut conn = super::common::Conn::new(stream);
    conn.hello_cli();
    conn
}

/// The next connection the daemon opens to `listener`. The socket is dropped,
/// so the handshake fails and the dialer goes into backoff.
fn expect_dial(listener: &TcpListener, why: &str) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match listener.accept() {
            Ok(_) => return,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => panic!("accept: {e}"),
        }
        assert!(Instant::now() < deadline, "{why}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// A member whose only peer is `listener`: dialled once, refused, and now
/// waiting out its backoff on the frozen clock. Nothing steps that clock, so
/// a second connection can only come from a reconnect. `more` is further
/// configuration, such as a relay.
fn leaf_with_a_peer_in_backoff(more: &str) -> (Fixture, Fixture, TcpListener) {
    let mut leaf = Fixture::new();
    let root = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{address}'\n{more}"),
    );
    leaf.start();
    expect_dial(&listener, "missing initial dial");
    // "backoff" is published before dialer_loop arms wake.notified() and
    // clock.sleep("intercom-mesh-dial"). Wait for that sleeper on wall time so
    // messaging_reconnect cannot lose the wakeup or step the frozen clock.
    let armed_by = Instant::now() + TIMEOUT;
    loop {
        let status =
            common::clock_request(&leaf.root.join("manager"), json!({"type":"clock_status"}));
        if status["pending"].as_array().is_some_and(|pending| {
            pending
                .iter()
                .any(|timer| timer["label"] == "intercom-mesh-dial")
        }) {
            break;
        }
        assert!(
            Instant::now() < armed_by,
            "backoff sleeper never armed: {status}"
        );
        thread::sleep(Duration::from_millis(5));
    }
    (leaf, root, listener)
}

#[test]
fn mesh_reconnect_skips_dial_backoff() {
    let (leaf, _root, listener) = leaf_with_a_peer_in_backoff("");
    // Observe an actual second connection without advancing daemon time.
    // Reconnect resets the jitter range, so both retryAt values can be identical.
    let mut conn = manager_conn(&leaf);
    conn.request_ok(json!({"type":"messaging_reconnect"}));
    expect_dial(
        &listener,
        "reconnect did not skip backoff without a clock advance",
    );
}

/// The rows `mesh status --json` prints.
fn peer_rows(fixture: &Fixture) -> Vec<Value> {
    let (ok, stdout, stderr) = run_cli(fixture, &["mesh", "status", "--json"]);
    assert!(ok, "{stderr}");
    let status: Value = serde_json::from_str(&stdout).unwrap();
    status["peers"].as_array().unwrap().clone()
}

fn wait_rows(fixture: &Fixture, why: &str, settled: impl Fn(&[Value]) -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let rows = peer_rows(fixture);
        if settled(&rows) {
            return;
        }
        assert!(Instant::now() < deadline, "{why}: {rows:?}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn silent_listener() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap().to_string();
    (listener, address)
}

fn dials(listener: &TcpListener) -> usize {
    std::iter::from_fn(|| listener.accept().ok()).count()
}

/// A device at two addresses and another device at one, all of which refuse
/// the handshake.
#[test]
fn a_paused_device_is_not_dialled_at_any_address_until_it_is_resumed() {
    let mut leaf = Fixture::new();
    let root = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    let (one, two, other) = (silent_listener(), silent_listener(), silent_listener());
    let (first, second) = (device_fp(&root), "b".repeat(64));
    let peer = |address: &str, key: &str| format!("[[mesh.peers]]\naddress = '{address}'\nkey = '{key}'\n");
    configure_mesh(
        &leaf,
        &format!(
            "[mesh]\nlisten = '127.0.0.1:0'\n{}{}{}",
            peer(&one.1, &first),
            format_args!("[[mesh.peers]]\naddress = '{}'\n", two.1),
            peer(&other.1, &second)
        ),
    );
    // One of its addresses is configured without a key: the peer book says
    // whose it is.
    let book = json!({"version":1,"peers":[{
        "fingerprint":first, "name":"rooty",
        "addresses":[{"addr":two.1,"source":"handshake","lastSeenMs":1}],
    }]});
    fs::write(leaf.root.join("state/mesh/mesh-peers.json"), serde_json::to_vec(&book).unwrap()).unwrap();
    leaf.start();
    let clear = || dials(&one.0) + dials(&two.0) + dials(&other.0);
    wait_rows(&leaf, "the first dials never failed", |rows| {
        clear();
        !rows.is_empty() && rows.iter().all(|row| row["state"] == "backoff")
    });

    // One device is dialled again on request, and no other.
    let (ok, stdout, stderr) = run_cli(&leaf, &["mesh", "reconnect", &second[..12]]);
    assert!(ok, "{stderr}");
    assert_eq!(stdout.trim(), format!("reconnect requested for {}", &second[..12]));
    expect_dial(&other.0, "the named device was not dialled");
    assert_eq!((dials(&one.0), dials(&two.0)), (0, 0), "the other device was dialled as well");

    let (ok, stdout, stderr) = run_cli(&leaf, &["mesh", "peers", "pause", &first[..12]]);
    assert!(ok, "{stderr}");
    assert_eq!(stdout.trim(), format!("paused rooty ({}): it is no longer dialled", &first[..12]));
    let is_paused = |rows: &[Value]| {
        rows.iter().filter(|row| row["fingerprint"] != second.as_str()).all(|row| row["state"] == "paused" && row["paused"] == true)
    };
    wait_rows(&leaf, "it is not listed as paused", is_paused);
    clear();
    // Longer than the longest backoff.
    leaf.let_pass(60_000);
    assert_eq!((dials(&one.0), dials(&two.0)), (0, 0), "a paused device was dialled");
    assert!(dials(&other.0) > 0, "the other device is dialled as before");
    wait_rows(&leaf, "it never went back to waiting", |rows| {
        clear();
        rows.iter().filter(|row| row["fingerprint"] == second.as_str()).all(|row| row["state"] == "backoff")
    });
    let (_, stdout, _) = reconnect_command(&leaf);
    assert_eq!(stdout, "reconnect requested for 1 mesh peer (0 connected); 1 paused peer is skipped\n");
    expect_dial(&other.0, "reconnect dials the device that is not paused");
    assert_eq!((dials(&one.0), dials(&two.0)), (0, 0), "reconnect dialled a paused device");

    // The pause outlives the daemon.
    leaf.stop();
    leaf.start();
    expect_dial(&other.0, "the other device is dialled after a restart");
    wait_rows(&leaf, "the pause ended with the daemon", is_paused);
    leaf.let_pass(60_000);
    assert_eq!((dials(&one.0), dials(&two.0)), (0, 0), "a paused device was dialled after a restart");

    let (ok, stdout, stderr) = run_cli(&leaf, &["mesh", "peers", "resume", &first[..12]]);
    assert!(ok, "{stderr}");
    assert_eq!(stdout.trim(), format!("resumed rooty ({}): dialling it now", &first[..12]));
    expect_dial(&one.0, "it was not dialled on resuming");
    expect_dial(&two.0, "its other address was not dialled on resuming");
    wait_rows(&leaf, "the dials never failed", |rows| {
        clear();
        rows.iter().all(|row| row["state"] == "backoff")
    });
    clear();
    let (ok, _, stderr) = run_cli(&leaf, &["mesh", "reconnect", "rooty"]);
    assert!(ok, "{stderr}");
    expect_dial(&one.0, "reconnect did not dial it");
    expect_dial(&two.0, "reconnect did not dial its address without a key");
    assert_eq!(dials(&other.0), 0, "the other device was dialled as well");
}

#[test]
fn a_pause_keeps_the_link_and_a_paused_device_may_link_again() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    connect_listed_pair(&mut root, &mut leaf);
    let linked = |fixture: &Fixture| {
        wait_rows(fixture, "the link of a paused device is not shown", |rows| {
            rows.iter().any(|row| row["paused"] == true && row["state"].as_str().unwrap().starts_with("connected"))
        });
    };
    // Each side pauses the other: the one that dialled, and the one that did not.
    for (fixture, peer) in [(&leaf, "rooty"), (&root, "leaf")] {
        let (ok, stdout, stderr) = run_cli(fixture, &["mesh", "peers", "pause", peer]);
        assert!(ok && stdout.contains("its link stays"), "{stdout}{stderr}");
        linked(fixture);
        fixture.let_pass(2_000);
        linked(fixture);
    }
    // Once the link has ended, the leaf does not dial the root again.
    let addr = wait_listening(&root);
    root.stop();
    wait_peer_state(&leaf, "disconnected");
    let listener = TcpListener::bind(&addr).unwrap();
    listener.set_nonblocking(true).unwrap();
    leaf.let_pass(60_000);
    assert_eq!(dials(&listener), 0, "the paused device was dialled after its link ended");
    drop(listener);
    configure_mesh(&root, &format!("[mesh]\nlisten = '{addr}'\n"));
    root.start();
    assert_eq!(wait_listening(&root), addr);
    // The leaf resumes: the root, which still pauses it, takes its link.
    let (ok, _, stderr) = run_cli(&leaf, &["mesh", "peers", "resume", "rooty"]);
    assert!(ok, "{stderr}");
    wait_peer_state(&leaf, "connected");
    linked(&root);
}

/// The root lists two devices named `leaf`: the one that is linked, and the
/// identity that machine had before it joined again.
#[test]
fn revoking_the_former_identity_of_a_name_leaves_its_live_namesake() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    let former = Fixture::new();
    provision_root(&root, "rooty");
    for member in [&former, &leaf] {
        join_from(&root, member, "leaf");
        redeem_member(&root, member);
    }
    let (listener, address) = silent_listener();
    let (gone, live) = (device_fp(&former), device_fp(&leaf));
    let book = json!({"version":1,"peers":[{
        "fingerprint":gone, "name":"leaf",
        "addresses":[{"addr":address,"source":"handshake","lastSeenMs":1}],
    }]});
    fs::write(root.root.join("state/mesh/mesh-peers.json"), serde_json::to_vec(&book).unwrap()).unwrap();
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    configure_mesh(&leaf, &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"));
    leaf.start();
    wait_peer_state(&root, "connected");
    expect_dial(&listener, "the former identity is dialled");
    let (_, shown, _) = run_cli(&root, &["mesh", "status"]);
    for fp in [&gone, &live] {
        assert!(shown.contains(&format!("leaf ({})", &fp[..12])), "{shown}");
    }
    let (ok, _, stderr) = run_cli(&root, &["mesh", "peers", "pause", "leaf"]);
    assert!(!ok && stderr.contains(&gone[..12]) && stderr.contains(&live[..12]), "{stderr}");

    let (ok, _, stderr) = run_cli(&root, &["mesh", "revoke", &gone]);
    assert!(ok, "{stderr}");
    super::mesh::wait_timer(&root, "intercom-mesh-stamp", 250);
    root.let_pass(250);
    wait_rows(&root, "the revoked device is still listed", |rows| rows.iter().all(|row| row["fingerprint"] == live.as_str()));
    dials(&listener);
    root.let_pass(60_000);
    assert_eq!(dials(&listener), 0, "the revoked device is still dialled");
    let rows = peer_rows(&root);
    assert!(rows.iter().any(|row| row["state"].as_str().unwrap().starts_with("connected")), "{rows:?}");
    let (_, shown, _) = run_cli(&root, &["mesh", "status"]);
    assert!(!shown.contains(&live[..12]), "one device has the name now: {shown}");
}

/// What `pi-famulus mesh reconnect` printed and how it ended.
fn reconnect_command(fixture: &Fixture) -> (Option<i32>, String, String) {
    let out = fixture.run(&["mesh", "reconnect"]);
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// `pi-famulus mesh reconnect` as a user types it: exit 0, one line saying
/// what was asked to reconnect, and the peer that was waiting in backoff is
/// dialled again while its timer is still pending.
#[test]
fn mesh_reconnect_command_redials_a_peer_in_backoff_and_says_so() {
    let (leaf, _root, listener) = leaf_with_a_peer_in_backoff("");
    let status = daemon_status(&leaf);
    assert_eq!(status["mesh"]["peers"][0]["state"], "backoff", "{status}");

    assert_eq!(
        reconnect_command(&leaf),
        (
            Some(0),
            "reconnect requested for 1 mesh peer (0 connected)\n".into(),
            String::new()
        )
    );
    expect_dial(
        &listener,
        "the command did not redial the peer in backoff without a clock advance",
    );
}

/// Peers, and a relay section the daemon cannot read (here a pin that is no
/// fingerprint): the peer is dialled again, the command succeeds, and its
/// line says that the relay is not part of it and why.
#[test]
fn mesh_reconnect_command_redials_peers_and_reports_a_misconfigured_relay() {
    let (leaf, _root, listener) = leaf_with_a_peer_in_backoff(
        "[relay]\nurl = 'wss://127.0.0.1:1/relay/v1'\nkey = 'bad-pin'\n",
    );
    assert_eq!(
        reconnect_command(&leaf),
        (
            Some(0),
            "reconnect requested for 1 mesh peer (0 connected); the relay is not configured correctly \
             (InvalidRelayConfig: use wss://host[:port]/relay/v1 and a SHA-256 SPKI pin)\n"
                .into(),
            String::new()
        )
    );
    expect_dial(
        &listener,
        "the command did not redial the peer beside a misconfigured relay",
    );
}

/// A configured relay is part of what the command reconnects and reports,
/// with the state the link was in.
#[test]
fn mesh_reconnect_command_names_the_relay_when_one_is_configured() {
    let mut fixture = Fixture::new();
    provision_root(&fixture, "rooty");
    configure_mesh(
        &fixture,
        &format!(
            "[mesh]\nlisten = '127.0.0.1:0'\n[relay]\nurl = 'wss://127.0.0.1:1/relay/v1'\nkey = '{}'\n",
            "ab".repeat(32)
        ),
    );
    fixture.start();
    let (code, stdout, stderr) = reconnect_command(&fixture);
    assert_eq!((code, stderr.as_str()), (Some(0), ""), "{stdout}");
    assert!(
        stdout.starts_with("reconnect requested for the relay (") && stdout.ends_with(")\n"),
        "{stdout}"
    );
}

/// A mesh that runs with nobody to dial and no relay: the daemon takes the
/// request, and it applies to nothing. The command says that and fails, as
/// it does when the daemon itself refuses.
#[test]
fn mesh_reconnect_command_with_no_peer_and_no_relay_says_there_is_nothing_to_reconnect() {
    let mut fixture = Fixture::new();
    provision_root(&fixture, "rooty");
    configure_mesh(&fixture, "[mesh]\nlisten = '127.0.0.1:0'\n");
    fixture.start();
    assert_eq!(
        reconnect_command(&fixture),
        (
            Some(1),
            String::new(),
            "pi-famulus: nothing to reconnect: no mesh peer to dial and no relay is configured\n"
                .into()
        )
    );
}

#[test]
fn mesh_reconnect_refused_when_local_only_or_inactive() {
    let mut local = Fixture::new();
    provision_root(&local, "rooty");
    configure_mesh(&local, "[mesh]\nlisten = '127.0.0.1:0'\n");
    local.start_with(&["--local-only"], &[]);
    let mut conn = manager_conn(&local);
    let reply = conn.request(json!({"type":"messaging_reconnect"}));
    assert_eq!(reply["ok"], false, "{reply}");
    assert!(
        !reply["error"]["message"].as_str().unwrap_or("").is_empty(),
        "{reply}"
    );

    let mut inactive = Fixture::new();
    configure_mesh(&inactive, "[mesh]\nlisten = '127.0.0.1:0'\n");
    inactive.start();
    let mut conn = manager_conn(&inactive);
    let reply = conn.request(json!({"type":"messaging_reconnect"}));
    assert_eq!(reply["ok"], false, "{reply}");
    assert!(
        reply["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("inactive"),
        "{reply}"
    );
}

#[test]
fn mesh_dial_failure_is_logged_when_spawner_pipes_are_gone() {
    let mut leaf = Fixture::new();
    let root = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    let address = "127.0.0.1:1";
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{address}'\n"),
    );
    let mut child = leaf
        .base_command()
        .arg("daemon")
        .env("PI_FAMULUS_TEST_CLOCK", "manual")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    leaf.note_clock(Fixture::clock_env());
    let pid = child.id();
    let deadline = Instant::now() + TIMEOUT;
    let mut conn = loop {
        if let Ok(stream) = super::common::Transport::connect(&leaf.root.join("manager")) {
            let mut conn = super::common::Conn::new(stream);
            conn.hello_cli();
            break conn;
        }
        assert!(Instant::now() < deadline, "manager never listened");
        thread::sleep(Duration::from_millis(10));
    };
    drop(child.stdout.take());
    drop(child.stderr.take());
    leaf.child = Some(child);

    let deadline = Instant::now() + TIMEOUT;
    loop {
        let status = daemon_status(&leaf);
        if status["mesh"]["peers"][0]["state"] == "backoff" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "dialer never entered backoff: {status}"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let before = leaf.manager_log().matches(address).count();
    conn.request_ok(json!({"type":"messaging_reconnect"}));
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let log = leaf.manager_log();
        if log.matches(address).count() > before {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "forced mesh failure not logged: {log}"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(leaf.daemon_pid(), pid);
    assert!(
        unsafe { libc::kill(pid as i32, 0) } == 0,
        "daemon died after logging"
    );
    assert_eq!(conn.request_ok(json!({"type":"status"}))["pid"], pid);
}

#[test]
fn mesh_isolate_peer_machines_blocks_remote_idle_before_subscribe_bytes() {
    let mut leaf = Fixture::new();
    let peer = Fixture::new();
    provision_root(&leaf, "leaf");
    join_from(&leaf, &peer, "peer");
    configure_mesh(&leaf, "[mesh]\nlisten = '127.0.0.1:0'\n");
    fs::create_dir_all(leaf.root.join(".claude")).unwrap();
    fs::write(
        leaf.root.join(".claude/settings.json"),
        b"{\"isolatePeerMachines\":true}\n",
    )
    .unwrap();
    leaf.start();
    let addr = wait_listening(&leaf);
    let native = super::native::ClaudePeer::new(&leaf);
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local_identity(&peer), &addr, 0).unwrap();
    rt.block_on(async {
        established
            .send_text(
                r#"{"type":"snapshot","sessions":[{"id":"pi/root-session","name":"root-session","harness":"pi","status":"busy","notify_idle":true}]}"#,
            )
            .await
            .unwrap();
    });
    wait_listed(&leaf, "claude/native-fixture");
    leaf.let_pass(500);
    wait_listed(&leaf, "pi/root-session");
    let alias = super::native::alias_record(&leaf, "pi/root-session");
    let socket = alias["messagingSocketPath"].as_str().unwrap().to_string();
    let id = "223bfe8d-0039-4cbd-b1f9-a892a2773d38";
    native.send_control(
        &socket,
        json!({
            "type":"control",
            "action":"notify_when_idle",
            "from":format!("uds:{}", native.path.display()),
            "msg_id":id
        }),
    );
    let refused = native.frame_stepping(&leaf);
    assert_eq!(refused["action"], "peer_idle_notice", "{refused}");
    assert_eq!(refused["orig_msg_id"], id, "{refused}");
    assert_eq!(refused["state"], "unavailable", "{refused}");
    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(400);
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                break;
            }
            match tokio::time::timeout(left, established.read_text()).await {
                Ok(Ok(text)) => {
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    assert_ne!(frame["type"], "idle_subscribe", "{frame}");
                }
                Ok(Err(error)) => {
                    panic!("raw peer closed while checking for idle_subscribe: {error}")
                }
                Err(_) => break,
            }
        }
    });
}

#[test]
fn mesh_idle_cancel_on_the_watch_link_is_acked() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local_identity(&leaf), &addr, 0).unwrap();
    rt.block_on(async {
        established
            .send_text(
                r#"{"type":"snapshot","sessions":[{"id":"pi/dest","name":"dest","harness":"pi","status":"busy","notify_idle":true}]}"#,
            )
            .await
            .unwrap();
    });
    root.let_pass(500);
    wait_listed(&root, "pi/dest");
    let watcher = root.plugin("watcher", "busy");
    let (tx, rx) = std::sync::mpsc::channel();
    let send_thread = std::thread::spawn({
        let mut watcher = watcher;
        move || {
            let reply = watcher.ok(json!({"op":"subscribe_idle","to":"pi/dest"}));
            let _ = tx.send((reply, watcher));
        }
    });
    let subscribe = rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let text = tokio::time::timeout(left, established.read_text())
                .await
                .expect("idle_subscribe never arrived")
                .unwrap();
            let value: Value = serde_json::from_str(&text).unwrap();
            if value["type"] == "idle_subscribe" {
                return value;
            }
        }
    });
    let sub_id = subscribe["subscription_id"].as_str().unwrap().to_string();
    let rpc_id = subscribe["id"].as_str().unwrap().to_string();
    rt.block_on(async {
        established
            .send_text(&format!(
                r#"{{"type":"idle_subscribe","id":"{rpc_id}","rpc_reply":true,"subscription_id":"{sub_id}","status":"subscribed"}}"#
            ))
            .await
            .unwrap();
        let (subscribed, mut watcher) = rx.recv_timeout(Duration::from_secs(8)).unwrap();
        assert_eq!(subscribed["status"], "subscribed", "{subscribed}");
        let cancel = watcher.ok(json!({"op":"unregister"}));
        let _ = cancel;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let text = tokio::time::timeout(left, established.read_text())
                .await
                .expect("idle_cancel never arrived")
                .unwrap();
            let value: Value = serde_json::from_str(&text).unwrap();
            if value["type"] == "idle_cancel" {
                assert!(!value["id"].as_str().unwrap_or("").is_empty(), "{value}");
                established
                    .send_text(&format!(
                        r#"{{"type":"idle_cancel","id":"{}","rpc_reply":true}}"#,
                        value["id"].as_str().unwrap()
                    ))
                    .await
                    .unwrap();
                break;
            }
        }
        send_thread.join().unwrap();
    });
}

#[test]
fn mesh_two_peers_read_receipts_return_on_their_own_links() {
    let mut root = Fixture::new();
    let mut a = Fixture::new();
    let mut b = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &a, "a");
    join_from(&root, &b, "b");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    configure_mesh(
        &a,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    configure_mesh(
        &b,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    a.start();
    b.start();
    wait_peer_state(&a, "connected");
    wait_peer_state(&b, "connected");
    wait_member(&a);
    wait_member(&b);
    let mut target = root.plugin("root-session", "idle");
    let mut peer_a = a.plugin("a-session", "idle");
    let mut peer_b = b.plugin("b-session", "idle");
    root.let_pass(500);
    a.let_pass(500);
    b.let_pass(500);
    wait_listed_on(&a, "pi/root-session", &[&root]);
    wait_listed_on(&b, "pi/root-session", &[&root]);
    peer_a.ok(json!({"op":"send","to":"pi/root-session","body":"from-a"}));
    let da = target.event_stepping(&root, "deliver", 8_000);
    assert_eq!(da["body"], "from-a", "{da}");
    let ra = peer_a.event_stepping(&a, "receipt", 8_000);
    assert_eq!(ra["from"], "pi/root-session", "{ra}");
    peer_b.ok(json!({"op":"send","to":"pi/root-session","body":"from-b"}));
    let db = target.event_stepping(&root, "deliver", 8_000);
    assert_eq!(db["body"], "from-b", "{db}");
    let rb = peer_b.event_stepping(&b, "receipt", 8_000);
    assert_eq!(rb["from"], "pi/root-session", "{rb}");
    peer_a.no_event();
}

#[test]
fn mesh_late_local_read_survives_inbound_peer_disconnect() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let mut target = root.plugin("target", "idle");
    let rt = mesh_rt();
    let mut inbound = dial_on(&rt, local_identity(&leaf), &addr, 0).unwrap();
    wait_peer_state(&root, "connected");
    let mid = uuid::Uuid::new_v4().to_string();
    rt.block_on(async {
        advertise_pi(&mut inbound, "pi/leaf").await;
        inbound
            .send_text(
                &json!({"type":"send","id":"send-one","message_id":mid,
                "to":"pi/target","body":"read after disconnect","reply_to":"pi/leaf",
                "created_at_ms":0,"expires_at_ms":100_000})
                .to_string(),
            )
            .await
            .unwrap();
    });
    let delivered = target.event_stepping(&root, "deliver", 5_000);
    assert!(delivered["message_id"]
        .as_str()
        .unwrap()
        .starts_with("remote-"));

    drop(inbound);
    let deadline = root.deadline(TIMEOUT);
    while daemon_status(&root)["mesh"]["liveSockets"] != 0 {
        assert!(deadline.alive(), "inbound-only peer never disconnected");
        root.tick_within(&deadline);
    }
    target.ok(json!({"op":"receipt","message_id":delivered["message_id"],"status":"read"}));
    assert!(root.sessions().iter().any(|row| row["id"] == "pi/target"));
}

/// A sending daemon (`leaf`) and a receiving one (`root`) whose link the test
/// takes down and brings back. The leaf has no listener: only the leaf can
/// bring the link back, and the root keeps nothing of a link that has ended.
struct CutLink {
    at_root: String,
    leaf_pid: u32,
    as_leaf: std::sync::Arc<LocalIdentity>,
}

impl Drop for CutLink {
    /// A test that fails between `cut` and `restore` leaves the leaf
    /// stopped. Let it run again, so that its fixture can end it.
    fn drop(&mut self) {
        super::common::kill_pid(self.leaf_pid, libc::SIGCONT);
    }
}

impl CutLink {
    /// `root_config` goes ahead of the root's mesh section, and
    /// `before_start` runs on the root before its daemon starts.
    fn between(root_config: &str, before_start: impl FnOnce(&Fixture)) -> (Fixture, Fixture, Self) {
        Self::between_with(root_config, before_start, |root| root.start())
    }

    /// `between`, with the root's daemon started by `start`.
    fn between_with(
        root_config: &str,
        before_start: impl FnOnce(&Fixture),
        start: impl FnOnce(&mut Fixture),
    ) -> (Fixture, Fixture, Self) {
        let mut root = Fixture::new();
        let mut leaf = Fixture::new();
        provision_root(&root, "rooty");
        join_from(&root, &leaf, "leaf");
        redeem_member(&root, &leaf);
        before_start(&root);
        // The leaf dials the root at the address it is configured with.
        let at_root = reserve_addr().local_addr().unwrap().to_string();
        configure_mesh(
            &root,
            &format!("{root_config}[mesh]\nlisten = '{at_root}'\n"),
        );
        start(&mut root);
        wait_listening(&root);
        configure_mesh(
            &leaf,
            &format!("[mesh]\nlisten = ''\n[[mesh.peers]]\naddress = '{at_root}'\n"),
        );
        leaf.start();
        wait_peer_state(&leaf, "connected");
        wait_peer_state(&root, "connected");
        let leaf_pid = daemon_status(&leaf)["pid"].as_u64().unwrap() as u32;
        let as_leaf = local_identity(&leaf);
        (
            root,
            leaf,
            Self {
                at_root,
                leaf_pid,
                as_leaf,
            },
        )
    }

    /// Leave the root with a connection to the leaf that nobody reads, as a
    /// link that fails without closing does. The test opens it as the leaf,
    /// and the root uses it in place of the leaf's own. The leaf is stopped,
    /// so that it cannot dial again before `restore`.
    fn freeze(&self) -> (RawPeer, tokio::runtime::Runtime) {
        let rt = mesh_rt();
        let mut stand_in = dial_on(&rt, self.as_leaf.clone(), &self.at_root, 0).unwrap();
        super::common::kill_pid(self.leaf_pid, libc::SIGSTOP);
        // The root writes its sessions to the connection it now uses.
        rt.block_on(read_frame(&mut stand_in, |frame| {
            frame["type"] == "snapshot"
        }));
        (stand_in, rt)
    }

    /// Take the link down: the root closes the leaf's connection together
    /// with the one it used in its place.
    fn cut(&self, root: &Fixture) {
        drop(self.freeze());
        let deadline = Instant::now() + TIMEOUT;
        while !self.is_down(root) {
            assert!(
                Instant::now() < deadline,
                "the root never saw its link end: {}",
                daemon_status(root)
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn is_down(&self, root: &Fixture) -> bool {
        daemon_status(root)["mesh"]["liveSockets"] == 0
    }

    /// Bring the link back: the leaf dials again when its backoff has run
    /// out. Only the leaf's clock is stepped. The root answers a dial
    /// without its own.
    fn restore(&self, root: &Fixture, leaf: &Fixture) {
        super::common::kill_pid(self.leaf_pid, libc::SIGCONT);
        let deadline = leaf.deadline(Duration::from_secs(30));
        while daemon_status(root)["mesh"]["meshLinks"] != 1 {
            assert!(
                deadline.alive(),
                "the leaf never linked to the root again: {} log={}",
                daemon_status(leaf),
                leaf.log()
            );
            leaf.tick_within(&deadline);
        }
        wait_peer_state(leaf, "connected");
    }
}

/// The sending session is shown `status` for its message: `message_status`
/// reports it, and the receipt has been pushed to the session.
fn sender_is_shown(leaf: &Fixture, sender: &mut Peer, mid: &Value, status: &str) {
    let recorded = || {
        leaf.connect()
            .ok(json!({"op":"message_status","message_id":mid}))["status"]
            .clone()
    };
    let deadline = leaf.deadline(TIMEOUT);
    while recorded() != status {
        assert!(
            deadline.alive(),
            "the sender is still shown {} for a message that is {status}",
            recorded()
        );
        leaf.tick_within(&deadline);
    }
    let receipt = sender.event("receipt");
    assert_eq!(receipt["message_id"], *mid, "{receipt}");
    assert_eq!(receipt["status"], status, "{receipt}");
}

/// The sending session is shown `status` for every one of `messages`, in
/// the order it sent them. It takes each receipt as it comes, as a session
/// does.
fn sender_is_shown_all(leaf: &Fixture, sender: &mut Peer, messages: &[Value], status: &str) {
    for (shown, mid) in messages.iter().enumerate() {
        let receipt = sender.event_stepping(leaf, "receipt", 5_000);
        assert_eq!(receipt["status"], status, "{receipt}");
        assert_eq!(
            receipt["message_id"],
            *mid,
            "the sender was shown {status} for {shown} of its {} messages, and then: {receipt}",
            messages.len()
        );
    }
    let last = messages.last().unwrap();
    let recorded = || {
        leaf.connect()
            .ok(json!({"op":"message_status","message_id":last}))["status"]
            .clone()
    };
    let deadline = leaf.deadline(TIMEOUT);
    while recorded() != status {
        assert!(
            deadline.alive(),
            "the sender's last message is recorded as {}",
            recorded()
        );
        leaf.tick_within(&deadline);
    }
}

/// The leaf lists the root's `id`: its sessions can send to it.
fn listed_on_the_leaf(root: &Fixture, leaf: &Fixture, id: &str) {
    root.let_pass(500);
    leaf.let_pass(500);
    wait_listed_on(leaf, id, &[root]);
}

#[test]
fn mesh_read_receipt_reaches_the_sender_after_the_link_was_replaced() {
    let (root, leaf, link) = CutLink::between("", |_| {});
    let mut target = root.plugin("target", "idle");
    let mut sender = leaf.plugin("sender", "idle");
    listed_on_the_leaf(&root, &leaf, "pi/target");
    let sent =
        sender.ok(json!({"op":"send","to":"pi/target","body":"read after the link came back"}));
    assert_eq!(sent["status"], "accepted", "{sent}");
    let deliver = target.event_stepping(&root, "deliver", 5_000);
    sender_is_shown(&leaf, &mut sender, &sent["message_id"], "delivered");

    link.cut(&root);
    link.restore(&root, &leaf);
    target.ok(json!({"op":"receipt","message_id":deliver["message_id"],"status":"read"}));
    sender_is_shown(&leaf, &mut sender, &sent["message_id"], "read");
}

#[test]
fn mesh_read_receipt_made_while_the_link_is_down_reaches_the_sender_after_reconnect() {
    let (root, leaf, link) = CutLink::between("", |_| {});
    let mut target = root.plugin("target", "idle");
    let mut sender = leaf.plugin("sender", "idle");
    listed_on_the_leaf(&root, &leaf, "pi/target");
    let sent =
        sender.ok(json!({"op":"send","to":"pi/target","body":"read while the link is down"}));
    assert_eq!(sent["status"], "accepted", "{sent}");
    let deliver = target.event_stepping(&root, "deliver", 5_000);
    sender_is_shown(&leaf, &mut sender, &sent["message_id"], "delivered");

    link.cut(&root);
    target.ok(json!({"op":"receipt","message_id":deliver["message_id"],"status":"read"}));
    assert!(
        link.is_down(&root),
        "the link came back before the target had read the message"
    );
    link.restore(&root, &leaf);
    sender_is_shown(&leaf, &mut sender, &sent["message_id"], "read");
}

/// The new link shows and its session has not started when the target reads
/// the message. The receipt waits for the session, which writes it.
#[test]
fn mesh_read_receipt_made_before_the_session_of_the_new_link_starts_reaches_the_sender() {
    let (root, leaf, link) = CutLink::between_with(
        "",
        |_| {},
        |root| {
            let hold = root.root.join("hold-session");
            root.start_with(
                &[],
                &[("PI_FAMULUS_MESH_HOLD_SESSION", &hold.to_string_lossy())],
            );
        },
    );
    let mut target = root.plugin("target", "idle");
    let mut sender = leaf.plugin("sender", "idle");
    listed_on_the_leaf(&root, &leaf, "pi/target");
    let sent =
        sender.ok(json!({"op":"send","to":"pi/target","body":"read before the session starts"}));
    assert_eq!(sent["status"], "accepted", "{sent}");
    let deliver = target.event_stepping(&root, "deliver", 5_000);
    sender_is_shown(&leaf, &mut sender, &sent["message_id"], "delivered");

    link.cut(&root);
    let (hold, held) = (
        root.root.join("hold-session"),
        root.root.join("hold-session.held"),
    );
    fs::write(&hold, b"").unwrap();
    link.restore(&root, &leaf);
    let deadline = Instant::now() + TIMEOUT;
    while !held.exists() {
        assert!(
            Instant::now() < deadline,
            "the root never stopped before the session of the link"
        );
        thread::sleep(Duration::from_millis(10));
    }
    target.ok(json!({"op":"receipt","message_id":deliver["message_id"],"status":"read"}));
    fs::remove_file(&hold).unwrap();
    sender_is_shown(&leaf, &mut sender, &sent["message_id"], "read");
}

#[test]
fn mesh_delivery_that_ends_after_the_link_was_replaced_is_reported_to_the_sender() {
    let (root, leaf, link) = CutLink::between("", |_| {});
    let mut target = root.plugin("target", "idle");
    let mut sender = leaf.plugin("sender", "idle");
    listed_on_the_leaf(&root, &leaf, "pi/target");
    // Larger than the socket's buffers: the root is still writing it to the
    // target, which has read none of it, while the link goes and returns.
    let body = "d".repeat(900 * 1024);
    let sent = sender.ok(json!({"op":"send","to":"pi/target","body":body}));
    assert_eq!(sent["status"], "accepted", "{sent}");
    target.wait_incoming();

    link.cut(&root);
    link.restore(&root, &leaf);
    let deliver = target.event("deliver");
    sender_is_shown(&leaf, &mut sender, &sent["message_id"], "delivered");
    target.ok(json!({"op":"receipt","message_id":deliver["message_id"],"status":"read"}));
    sender_is_shown(&leaf, &mut sender, &sent["message_id"], "read");
}

#[test]
fn mesh_webhook_result_while_the_link_is_down_reaches_the_sender_after_reconnect() {
    // The endpoint answers a POST when the test lets it. The root handles
    // the messages for one target in order, so the second POST arrives once
    // the first message is settled, its receipt included.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (posted, posted_rx) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 4096];
            let read = stream.read(&mut request).unwrap();
            posted.send(read).unwrap();
            let _ = held.recv_timeout(Duration::from_secs(30));
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
    });
    let (root, leaf, link) = CutLink::between(
        &format!("[[endpoint]]\nname = 'hook'\nurl = '{url}'\n"),
        |_| {},
    );
    let mut sender = leaf.plugin("sender", "idle");
    listed_on_the_leaf(&root, &leaf, "webhook/hook");
    let mut send = |body: &str| {
        let sent = sender.ok(json!({"op":"send","to":"webhook/hook@rooty","body":body}));
        assert_eq!(sent["status"], "accepted", "{sent}");
        sent["message_id"].clone()
    };
    let (first, second) = (
        send("answered while the link is down"),
        send("answered after it"),
    );
    let posted =
        |why: &str| assert!(posted_rx.recv_timeout(Duration::from_secs(10)).expect(why) > 0);
    posted("the root never posted the first message");

    link.cut(&root);
    release.send(()).unwrap();
    posted("the root never posted the second message");
    assert!(
        link.is_down(&root),
        "the link came back before the endpoint had answered"
    );
    link.restore(&root, &leaf);
    sender_is_shown(&leaf, &mut sender, &first, "delivered");
    release.send(()).unwrap();
    sender_is_shown(&leaf, &mut sender, &second, "delivered");
}

#[test]
fn mesh_read_receipt_for_a_message_taken_without_the_ledger_reaches_the_sender_after_reconnect() {
    // Another manager of the same state directory holds the ingress ledger.
    // The root then takes direct messages without it, under their own ids,
    // and returns their receipts on the link they came from.
    let mut ledger_owner = None;
    let (root, leaf, link) = CutLink::between("", |root| {
        let lock = root.root.join("state/mesh/device-ingress.lock");
        let file = fs::File::create(&lock).unwrap();
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o600)).unwrap();
        file.lock().unwrap();
        ledger_owner = Some(file);
    });
    let mut target = root.plugin("target", "idle");
    let mut sender = leaf.plugin("sender", "idle");
    listed_on_the_leaf(&root, &leaf, "pi/target");
    let sent =
        sender.ok(json!({"op":"send","to":"pi/target","body":"read while the link is down"}));
    assert_eq!(sent["status"], "accepted", "{sent}");
    let deliver = target.event_stepping(&root, "deliver", 5_000);
    assert_eq!(
        deliver["message_id"], sent["message_id"],
        "the root used its ledger: {deliver}"
    );
    sender_is_shown(&leaf, &mut sender, &sent["message_id"], "delivered");

    link.cut(&root);
    target.ok(json!({"op":"receipt","message_id":deliver["message_id"],"status":"read"}));
    assert!(
        link.is_down(&root),
        "the link came back before the target had read the message"
    );
    link.restore(&root, &leaf);
    sender_is_shown(&leaf, &mut sender, &sent["message_id"], "read");
    drop(ledger_owner);
}

#[test]
fn mesh_every_receipt_made_while_the_link_is_down_reaches_the_sender() {
    // As many as wait for one device at most.
    const MESSAGES: usize = 256;
    let (root, leaf, link) = CutLink::between("", |_| {});
    let mut target = root.plugin("target", "idle");
    let mut sender = leaf.plugin("sender", "idle");
    listed_on_the_leaf(&root, &leaf, "pi/target");
    let (mut sent, mut delivered) = (Vec::new(), Vec::new());
    for n in 0..MESSAGES {
        let reply = sender.ok(json!({"op":"send","to":"pi/target","body":format!("message {n}")}));
        sent.push(reply["message_id"].clone());
        delivered.push(target.event_stepping(&root, "deliver", 5_000)["message_id"].clone());
    }
    sender_is_shown_all(&leaf, &mut sender, &sent, "delivered");

    link.cut(&root);
    for message in &delivered {
        target.ok(json!({"op":"receipt","message_id":message,"status":"read"}));
    }
    assert!(
        link.is_down(&root),
        "the link came back before the target had read the messages"
    );
    link.restore(&root, &leaf);
    sender_is_shown_all(&leaf, &mut sender, &sent, "read");
}

#[test]
fn mesh_device_that_is_owed_a_receipt_is_not_a_machine_while_it_has_no_link() {
    let (root, leaf, link) = CutLink::between("", |_| {});
    let mut target = root.plugin("target", "idle");
    let mut sender = leaf.plugin("sender", "idle");
    listed_on_the_leaf(&root, &leaf, "pi/target");
    let sent =
        sender.ok(json!({"op":"send","to":"pi/target","body":"read while the link is down"}));
    let deliver = target.event_stepping(&root, "deliver", 5_000);
    sender_is_shown(&leaf, &mut sender, &sent["message_id"], "delivered");

    link.cut(&root);
    target.ok(json!({"op":"receipt","message_id":deliver["message_id"],"status":"read"}));
    // Once a minute the root names the devices its registry lists.
    root.let_pass(61_000);
    let (ok, stdout, stderr) = run_cli(&root, &["agents", "--machine", "leaf"]);
    assert!(
        !ok && stdout.is_empty(),
        "the root lists sessions of a machine it has no link to: {stdout:?}"
    );
    assert!(stderr.contains("no machine named 'leaf'"), "{stderr}");
    link.restore(&root, &leaf);
    sender_is_shown(&leaf, &mut sender, &sent["message_id"], "read");
}

#[test]
fn mesh_device_that_joins_again_is_reached_by_its_name_while_a_receipt_waits_for_its_former_key() {
    let (root, mut leaf, link) = CutLink::between("", |_| {});
    let mut target = root.plugin("target", "idle");
    let mut sender = leaf.plugin("sender", "idle");
    listed_on_the_leaf(&root, &leaf, "pi/target");
    let sent =
        sender.ok(json!({"op":"send","to":"pi/target","body":"read while the link is down"}));
    let deliver = target.event_stepping(&root, "deliver", 5_000);
    sender_is_shown(&leaf, &mut sender, &sent["message_id"], "delivered");

    link.cut(&root);
    target.ok(json!({"op":"receipt","message_id":deliver["message_id"],"status":"read"}));
    root.let_pass(61_000);
    // The leaf leaves the mesh and joins it again: the same name, another
    // key. The receipt is owed to the key it had.
    drop((link, sender));
    leaf.stop();
    leave(&mesh_home(&leaf), true, false, false).unwrap();
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    // The root takes the change of its registry, which lists both devices
    // as `leaf` now. It does that here, before the leaf dials, and not at
    // some point after.
    advance_clock(&root, 250);
    wait_timer(&root, "intercom-mesh-stamp", 250);
    wait_listening(&root);
    leaf.start();
    wait_peer_state(&leaf, "connected");
    let _again = leaf.plugin("again", "idle");
    leaf.let_pass(500);
    wait_listed_on(&root, "pi/again", &[&leaf]);
    assert_eq!(agents_on(&root, "leaf"), ["pi/again"]);
    let asked =
        target.call(json!({"op":"send","to":"pi/again@leaf","body":"to the leaf by its name"}));
    assert_eq!(asked["status"], "accepted", "{asked}");
}

#[test]
fn mesh_receipt_that_waited_ten_minutes_is_dropped() {
    let (root, leaf, link) = CutLink::between("", |_| {});
    let mut target = root.plugin("target", "idle");
    let mut sender = leaf.plugin("sender", "idle");
    listed_on_the_leaf(&root, &leaf, "pi/target");
    let sent =
        sender.ok(json!({"op":"send","to":"pi/target","body":"read while the link is down"}));
    let deliver = target.event_stepping(&root, "deliver", 5_000);
    sender_is_shown(&leaf, &mut sender, &sent["message_id"], "delivered");
    // The sender is shown the status of a second message, and the link ends
    // before the leaf has answered a ping after it.
    let shown = sender.ok(json!({"op":"send","to":"pi/target","body":"delivered, and never read"}));
    target.event_stepping(&root, "deliver", 5_000);
    sender_is_shown(&leaf, &mut sender, &shown["message_id"], "delivered");

    link.cut(&root);
    target.ok(json!({"op":"receipt","message_id":deliver["message_id"],"status":"read"}));
    // The sender forgets a message ten minutes after its last status, so a
    // receipt that old is of no use to it. This sender is six minutes on,
    // which the handshake allows between two clocks, and would still take it.
    advance_clock(&root, 10 * 60 * 1000);
    root.let_pass(500);
    super::common::kill_pid(link.leaf_pid, libc::SIGCONT);
    advance_clock(&leaf, 6 * 60 * 1000);
    link.restore(&root, &leaf);
    wait_listed_on(&leaf, "pi/target", &[&root]);
    // The next status the sender is shown is that of a message it sends
    // now: the receipt for the first did not come with the link.
    let again = sender.ok(json!({"op":"send","to":"pi/target","body":"after the link came back"}));
    target.event_stepping(&root, "deliver", 5_000);
    sender_is_shown(&leaf, &mut sender, &again["message_id"], "delivered");
    let first = leaf
        .connect()
        .ok(json!({"op":"message_status","message_id":sent["message_id"]}));
    assert_eq!(first["status"], "delivered", "{first}");
    // The root says which receipt went, and for which device.
    let dropped = format!(
        "dropped receipt \"read\" for message {:?} of device",
        sent["message_id"].as_str().unwrap()
    );
    let logged = root.manager_log();
    assert!(
        logged
            .lines()
            .any(|line| line.contains(&dropped) && line.contains("10 minutes")),
        "the root logged no dropped receipt: {logged}"
    );
    // The receipt the sender was shown went too. It was only kept in case
    // the leaf had not read it, and nothing is said of it.
    let shown = format!("{:?}", shown["message_id"].as_str().unwrap());
    assert!(
        !logged.contains(&shown),
        "the root reports a receipt as dropped that the sender was shown: {logged}"
    );
}

#[test]
fn mesh_read_receipt_written_to_a_link_that_had_failed_reaches_the_sender_after_reconnect() {
    let (root, leaf, link) = CutLink::between("", |_| {});
    let mut target = root.plugin("target", "idle");
    let mut sender = leaf.plugin("sender", "idle");
    listed_on_the_leaf(&root, &leaf, "pi/target");
    let sent =
        sender.ok(json!({"op":"send","to":"pi/target","body":"read on a link that had failed"}));
    let deliver = target.event_stepping(&root, "deliver", 5_000);
    sender_is_shown(&leaf, &mut sender, &sent["message_id"], "delivered");

    // The link fails without closing. The root still writes to it, and
    // learns that nobody reads when its ping is not answered.
    let failed = link.freeze();
    wait_timer(&root, "intercom-mesh-ping", PING_INTERVAL_MS);
    target.ok(json!({"op":"receipt","message_id":deliver["message_id"],"status":"read"}));
    root.let_pass(PING_INTERVAL_MS);
    wait_timer(&root, "intercom-mesh-pong", PONG_WAIT_MS);
    root.let_pass(PONG_WAIT_MS);
    wait_peer_state_wall(&root, "disconnected");
    drop(failed);
    link.restore(&root, &leaf);
    sender_is_shown(&leaf, &mut sender, &sent["message_id"], "read");
}

/// The level a session announces in its hello decides the reply address.
#[test]
fn mesh_a_session_of_protocol_8_is_given_the_senders_device() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    connect_listed_pair(&mut root, &mut leaf);
    let mut root_peer = root.plugin_speaking("root-session", "idle", 8);
    let mut leaf_peer = leaf.plugin("leaf-session", "idle");
    root.let_pass(500);
    leaf.let_pass(500);
    wait_listed(&leaf, "pi/root-session");
    leaf_peer.ok(json!({"op":"send","to":"pi/root-session","body":"hello-mesh"}));
    let deliver = root_peer.event_stepping(&root, "deliver", 5_000);
    let address = format!("pi/leaf-session@{}", fingerprint(local_identity(&leaf).device_spki()));
    assert_eq!(deliver["reply_to"], address.as_str(), "{deliver}");
}

#[test]
fn mesh_send_ack_is_success_and_receipts_flow_to_the_sender() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    connect_listed_pair(&mut root, &mut leaf);
    let mut root_peer = root.plugin("root-session", "idle");
    let mut leaf_peer = leaf.plugin("leaf-session", "idle");
    root.let_pass(500);
    leaf.let_pass(500);
    wait_listed(&leaf, "pi/root-session");
    let sent = leaf_peer.ok(json!({
        "op": "send",
        "to": "pi/root-session",
        "body": "hello-mesh"
    }));
    assert_eq!(sent["status"], "accepted", "{sent}");
    let deliver = root_peer.event_stepping(&root, "deliver", 5_000);
    assert_eq!(deliver["body"], "hello-mesh", "{deliver}");
    assert_ne!(deliver["from"], "relay", "{deliver}");
    assert_eq!(deliver["from"], "pi/leaf-session", "{deliver}");
    assert_eq!(deliver["machine_id"], "leaf", "{deliver}");
    let receipt = leaf_peer.event_stepping(&leaf, "receipt", 5_000);
    assert_eq!(receipt["message_id"], sent["message_id"], "{receipt}");
    assert!(
        ["held", "delivered", "read"].contains(&receipt["status"].as_str().unwrap_or("")),
        "{receipt}"
    );
}

#[test]
fn mesh_early_receipt_before_ack_keeps_exact_message_id() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local_identity(&leaf), &addr, 0).unwrap();
    wait_peer_state(&root, "connected");
    rt.block_on(async {
        established
            .send_text(
                r#"{"type":"snapshot","sessions":[{"id":"pi/dest","name":"dest","harness":"pi"}]}"#,
            )
            .await
            .unwrap();
    });
    root.let_pass(500);
    wait_listed(&root, "pi/dest");
    let sender = root.plugin("root-session", "idle");
    let send_thread = std::thread::spawn(move || {
        let mut sender = sender;
        let sent = sender.ok(json!({"op":"send","to":"pi/dest","body":"early"}));
        (sent, sender)
    });
    let mid = rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let text = tokio::time::timeout(left, established.read_text())
                .await
                .expect("raw peer never saw the send")
                .unwrap();
            let value: Value = serde_json::from_str(&text).unwrap();
            if value["type"] != "send" {
                continue;
            }
            let id = value["id"].clone();
            let mid = value["message_id"].as_str().unwrap().to_string();
            established
                .send_text(
                    &json!({"type":"receipt","message_id":&mid,"from":"pi/dest","status":"held"})
                        .to_string(),
                )
                .await
                .unwrap();
            established
                .send_text(
                    &json!({"type":"send","id":id,"rpc_reply":true,
                        "message_id":&mid,"status":"accepted"})
                    .to_string(),
                )
                .await
                .unwrap();
            break mid;
        }
    });
    let (sent, mut sender) = send_thread.join().expect("send RPC thread");
    assert_eq!(sent["message_id"], mid, "{sent}");
    // The send ack is applied on the incoming task; the held receipt is queued
    // to a worker. The plugin can observe held (or an earlier accepted ack)
    // before consider() commits the ledger.
    loop {
        let receipt = sender.event_stepping(&root, "receipt", 5_000);
        assert_eq!(receipt["message_id"], mid, "{receipt}");
        match receipt["status"].as_str() {
            Some("held") => break,
            Some("accepted") => continue,
            other => panic!("unexpected receipt status {other:?}: {receipt}"),
        }
    }
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let status = root
            .connect()
            .ok(json!({"op":"message_status","message_id":mid}));
        if status["status"] == "held" {
            break;
        }
        assert_eq!(status["status"], "accepted", "{status}");
        assert!(
            Instant::now() < deadline,
            "held receipt never committed: {status}"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn mesh_send_reaches_a_native_session() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    connect_listed_pair(&mut root, &mut leaf);
    let native = super::native::ClaudePeer::new(&root);
    let mut leaf_peer = leaf.plugin("leaf-session", "idle");
    wait_listed(&root, "claude/native-fixture");
    root.let_pass(500);
    leaf.let_pass(500);
    wait_listed(&leaf, "claude/native-fixture");
    let sent = leaf_peer.ok(json!({
        "op": "send",
        "to": "claude/native-fixture",
        "body": "mesh-native",
        "from_mode": "prompting"
    }));
    assert_eq!(sent["status"], "accepted", "{sent}");
    let user = native.frame_stepping(&root);
    let content = user["message"]["content"].as_str().unwrap_or("");
    assert!(
        content.contains("mesh-native"),
        "native did not receive mesh body: {user}"
    );
}

#[test]
fn mesh_offline_configured_peer_is_unavailable_and_not_delivered_after_reconnect() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    connect_listed_pair(&mut root, &mut leaf);
    let addr = wait_listening(&root);
    wait_member(&leaf);
    let root_peer = root.plugin("root-session", "idle");
    let mut leaf_peer = leaf.plugin("leaf-session", "idle");
    root.let_pass(500);
    leaf.let_pass(500);
    wait_listed(&leaf, "pi/root-session");
    drop(root_peer);
    root.stop();
    wait_peer_state_for(&leaf, "disconnected", Duration::from_secs(15));
    leaf.let_pass(1_000);
    let status = daemon_status(&leaf);
    assert_eq!(status["mesh"]["liveSockets"], 0, "{status}");
    let unknown = leaf.run(&["send", "pi/root-session", "gone"]);
    let err = String::from_utf8_lossy(&unknown.stderr);
    assert!(
        err.contains("unknown session") && !unknown.status.success(),
        "bare id after peer down: stdout={} stderr={err}",
        String::from_utf8_lossy(&unknown.stdout)
    );
    let unavailable = leaf.run(&["send", "pi/root-session@rooty", "gone"]);
    let out = format!(
        "{} {}",
        String::from_utf8_lossy(&unavailable.stdout),
        String::from_utf8_lossy(&unavailable.stderr)
    );
    assert!(
        out.contains("unavailable") || out.contains("not connected"),
        "id@label after peer down: {out}"
    );
    let closed = leaf_peer.call(json!({
        "op": "send",
        "to": "pi/root-session@rooty",
        "body": "after-close"
    }));
    assert_eq!(
        closed["status"], "unavailable",
        "closed-link send must be unavailable, not unknown: {closed}"
    );
    configure_mesh(&root, &format!("[mesh]\nlisten = '{addr}'\n"));
    root.start();
    let mut target = root.plugin("root-session", "idle");
    wait_listed_on(&leaf, "pi/root-session", &[&root]);
    let live = leaf_peer.ok(json!({"op":"send","to":"pi/root-session","body":"new-send"}));
    assert_eq!(live["status"], "accepted", "{live}");
    let first = target.event_stepping(&root, "deliver", 5_000);
    assert!(
        first["message_id"].as_str().unwrap().starts_with("remote-"),
        "offline send was replayed: {first}"
    );
    assert_eq!(first["body"], "new-send");
    target.no_event();
}

#[test]
fn mesh_duplicate_device_names_get_fingerprint_suffix_and_bare_name_is_refused() {
    let mut root = Fixture::new();
    let mut a = Fixture::new();
    let mut b = Fixture::new();
    provision_root(&root, "alpha");
    join_from(&root, &a, "castle");
    join_from(&root, &b, "castle");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    configure_mesh(
        &a,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    configure_mesh(
        &b,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    a.start();
    b.start();
    wait_peer_state(&a, "connected");
    wait_peer_state(&b, "connected");
    let _pa = a.plugin("a-session", "idle");
    let _pb = b.plugin("b-session", "idle");
    a.let_pass(1_000);
    b.let_pass(1_000);
    root.let_pass(1_000);
    wait_listed(&root, "pi/a-session");
    wait_listed(&root, "pi/b-session");
    let labels: Vec<String> = root
        .sessions()
        .into_iter()
        .filter(|row| row["id"] == "pi/a-session" || row["id"] == "pi/b-session")
        .map(|row| row["machine_id"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(labels.len(), 2, "{labels:?}");
    assert!(
        labels
            .iter()
            .all(|label| label.starts_with("castle#") && label.len() == 15),
        "expected castle#xxxxxxxx, got {labels:?}"
    );
    assert_ne!(labels[0], labels[1], "{labels:?}");
    let mut sender = root.connect();
    sender.reject(
        json!({"op":"send","to":"pi/a-session@castle","body":"x"}),
        "ambiguous",
    );
    // The CLI names both devices when asked for the name they share, and
    // one of them by its full label.
    let mut candidates = labels.clone();
    candidates.sort();
    let commands: [&[&str]; 3] = [
        &["agents", "--machine", "castle"],
        &["status", "--machine", "Castle.local"],
        &["workspace", "rm", "ws-x", "--machine", "castle"],
    ];
    for args in commands {
        let (ok, stdout, stderr) = run_cli(&root, args);
        assert!(
            !ok && stdout.is_empty(),
            "{args:?}: stdout {stdout:?} stderr {stderr}"
        );
        assert!(stderr.contains("ambiguous"), "{args:?}: {stderr}");
        assert_eq!(
            listed_machines(&stderr, "candidates: "),
            candidates,
            "{args:?}: {stderr}"
        );
    }
    assert_eq!(agents_on(&root, &labels[0]), ["pi/a-session"]);
}

#[test]
fn mesh_peer_sessions_leave_and_reappear_on_reconnect() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    connect_listed_pair(&mut root, &mut leaf);
    let addr = wait_listening(&root);
    wait_member(&leaf);
    let root_peer = root.plugin("root-session", "idle");
    let _leaf_peer = leaf.plugin("leaf-session", "idle");
    root.let_pass(500);
    leaf.let_pass(500);
    wait_listed(&leaf, "pi/root-session");
    drop(root_peer);
    root.stop();
    wait_peer_state_for(&leaf, "disconnected", Duration::from_secs(15));
    leaf.let_pass(1_000);
    assert!(
        leaf.sessions()
            .iter()
            .all(|row| row["id"] != "pi/root-session"),
        "gone peer session still listed: {:?}",
        leaf.sessions()
    );
    configure_mesh(&root, &format!("[mesh]\nlisten = '{addr}'\n"));
    root.start();
    let _root_peer = root.plugin("root-session", "idle");
    wait_listed_on(&leaf, "pi/root-session", &[&root]);
}

#[test]
fn mesh_wrong_link_receipt_is_ignored() {
    let mut root = Fixture::new();
    let mut target = Fixture::new();
    let spoof = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &target, "target");
    join_from(&root, &spoof, "spoof");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    configure_mesh(
        &target,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    target.start();
    wait_peer_state(&target, "connected");
    let mut root_peer = root.plugin("root-session", "idle");
    let _target_peer = target.plugin("target-session", "idle");
    root.let_pass(500);
    target.let_pass(500);
    wait_listed(&root, "pi/target-session");
    let sent = root_peer.ok(json!({
        "op": "send",
        "to": "pi/target-session",
        "body": "k4"
    }));
    let mid = sent["message_id"].as_str().unwrap().to_string();
    let _ = root_peer.event_stepping(&root, "receipt", 5_000);
    let local = local_identity(&spoof);
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local, &addr, 0).unwrap();
    rt.block_on(async {
        established
            .send_text(&format!(
                r#"{{"type":"receipt","message_id":"{mid}","from":"pi/target-session","status":"dropped"}}"#
            ))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
    });
    root.let_pass(500);
    root_peer.no_event();
}

#[test]
fn mesh_remote_messages_refuse_sends_zero_bytes_keeps_local_delivery() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    let path = root.root.join("client.toml");
    let text = fs::read_to_string(&path).unwrap().replacen(
        "[mesh]",
        "remote_messages = 'refuse'\n[mesh]",
        1,
    );
    fs::write(&path, text).unwrap();
    root.start();
    let addr = wait_listening(&root);
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    leaf.start();
    wait_peer_state(&leaf, "connected");
    let mut root_peer = root.plugin("root-session", "idle");
    let mut leaf_peer = leaf.plugin("leaf-session", "idle");
    root.let_pass(500);
    leaf.let_pass(500);
    wait_listed(&leaf, "pi/root-session");
    leaf_peer.reject(
        json!({"op":"send","to":"pi/root-session","body":"nope"}),
        "refuse",
    );
    root_peer.ok(json!({
        "op": "send",
        "to": "pi/root-session",
        "body": "local-ok"
    }));
    let deliver = root_peer.event_stepping(&root, "deliver", 5_000);
    assert_eq!(deliver["body"], "local-ok", "{deliver}");
}

#[test]
fn mesh_three_members_see_each_other_and_send() {
    let mut root = Fixture::new();
    let mut a = Fixture::new();
    let mut b = Fixture::new();
    provision_root(&root, "alpha");
    join_from(&root, &a, "a");
    join_from(&root, &b, "b");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    configure_mesh(
        &a,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    configure_mesh(
        &b,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    a.start();
    b.start();
    wait_peer_state(&a, "connected");
    wait_peer_state(&b, "connected");
    let mut root_peer = root.plugin("root-session", "idle");
    let _pa = a.plugin("a-session", "idle");
    let mut pb = b.plugin("b-session", "idle");
    root.let_pass(1_000);
    a.let_pass(1_000);
    b.let_pass(1_000);
    wait_listed_on(&root, "pi/a-session", &[&a]);
    wait_listed_on(&root, "pi/b-session", &[&b]);
    wait_listed_on(&a, "pi/root-session", &[&root]);
    wait_listed_on(&b, "pi/root-session", &[&root]);
    let sent = pb.ok(json!({
        "op": "send",
        "to": "pi/root-session",
        "body": "from-b"
    }));
    assert_eq!(sent["status"], "accepted", "{sent}");
    let deliver = root_peer.event_stepping(&root, "deliver", 5_000);
    assert_eq!(deliver["body"], "from-b", "{deliver}");
}

#[test]
fn mesh_send_refuses_hostile_reply_to_and_from_mode_before_injection() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let mut target = root.plugin("target", "busy");
    let local = local_identity(&leaf);
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local, &addr, 0).unwrap();
    wait_peer_state(&root, "connected");
    let mid = uuid::Uuid::new_v4().to_string();
    let ack = rt.block_on(async {
        established
            .send_text(&format!(
                r#"{{"type":"send","id":"h1","message_id":"{mid}","to":"pi/target","body":"hostile","reply_to":"not-an-id","from_mode":"nope"}}"#
            ))
            .await
            .unwrap();
        loop {
            let text = established.read_text().await.unwrap();
            let value: Value = serde_json::from_str(&text).unwrap();
            if value["id"] == "h1" || value["type"] == "error" {
                return value;
            }
        }
    });
    assert_eq!(ack["type"], "error", "{ack}");
    root.let_pass(500);
    target.no_event();
}

#[test]
fn mesh_ignores_peer_supplied_from_on_inject() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let mut target = root.plugin("target", "idle");
    let local = local_identity(&leaf);
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local, &addr, 0).unwrap();
    wait_peer_state(&root, "connected");
    let mid = uuid::Uuid::new_v4().to_string();
    rt.block_on(async {
        advertise_pi(&mut established, "pi/leaf-session").await;
        established
            .send_text(&format!(
                r#"{{"type":"send","id":"f1","message_id":"{mid}","to":"pi/target","body":"spoof","reply_to":"pi/leaf-session","from":"pi/target","created_at_ms":0,"expires_at_ms":100000}}"#
            ))
            .await
            .unwrap();
    });
    let deliver = target.event_stepping(&root, "deliver", 5_000);
    assert_eq!(deliver["body"], "spoof", "{deliver}");
    assert_ne!(deliver["from"], "pi/target", "{deliver}");
    assert_eq!(deliver["from"], "pi/leaf-session", "{deliver}");
}

#[test]
fn mesh_duplicate_delivery_is_injected_once() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let mut target = root.plugin("target", "idle");
    let local = local_identity(&leaf);
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local, &addr, 0).unwrap();
    wait_peer_state(&root, "connected");
    let mid = uuid::Uuid::new_v4().to_string();
    let frame_a = format!(
        r#"{{"type":"send","id":"rpc-a","message_id":"{mid}","to":"pi/target","body":"once","reply_to":"pi/leaf-session","created_at_ms":0,"expires_at_ms":100000}}"#
    );
    let frame_b = format!(
        r#"{{"type":"send","id":"rpc-b","message_id":"{mid}","to":"pi/target","body":"once","reply_to":"pi/leaf-session","created_at_ms":0,"expires_at_ms":100000}}"#
    );
    rt.block_on(async {
        advertise_pi(&mut established, "pi/leaf-session").await;
        established.send_text(&frame_a).await.unwrap();
        established.send_text(&frame_b).await.unwrap();
    });
    let first = target.event_stepping(&root, "deliver", 5_000);
    assert_eq!(first["body"], "once", "{first}");
    assert!(
        first["message_id"].as_str().unwrap().starts_with("remote-"),
        "{first}"
    );
    root.let_pass(1_000);
    target.no_event();
}

#[test]
fn mesh_invalid_ack_is_protocol_error_not_unavailable_and_never_resends() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let local = local_identity(&leaf);
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local, &addr, 0).unwrap();
    wait_peer_state(&root, "connected");
    rt.block_on(async {
        established
            .send_text(
                r#"{"type":"snapshot","sessions":[{"id":"pi/dest","name":"dest","harness":"pi"}]}"#,
            )
            .await
            .unwrap();
    });
    root.let_pass(500);
    wait_listed(&root, "pi/dest");
    let mut sender = root.plugin("root-session", "idle");
    let send_thread = std::thread::spawn(move || {
        sender.reject(
            json!({"op":"send","to":"pi/dest","body":"once"}),
            "protocol",
        );
    });
    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let text = tokio::time::timeout(left, established.read_text())
                .await
                .expect("raw peer never saw a send")
                .unwrap();
            let value: Value = serde_json::from_str(&text).unwrap();
            if value["type"] == "send" {
                let id = value["id"].clone();
                established
                    .send_text(&format!(
                        r#"{{"type":"send","id":{},"rpc_reply":true,"message_id":"00000000-0000-0000-0000-000000000001","status":"accepted"}}"#,
                        id
                    ))
                    .await
                    .unwrap();
                break;
            }
        }
    });
    send_thread.join().expect("send RPC thread");
    root.let_pass(500);
    rt.block_on(assert_no_mesh_send(&mut established));
}

async fn assert_no_mesh_send(peer: &mut pi_famulus::intercom::mesh::handshake::Established) {
    let _ = tokio::time::timeout(Duration::from_millis(500), async {
        while let Ok(text) = peer.read_text().await {
            let frame: Value = serde_json::from_str(&text).unwrap();
            assert_ne!(frame["type"], "send", "unexpected resend: {frame}");
        }
    })
    .await;
}

fn dropped_after_write_case(advance_ms: u64, reconnect: bool) -> Value {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let local = local_identity(&leaf);
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local, &addr, 0).unwrap();
    wait_peer_state(&root, "connected");
    rt.block_on(async {
        established
            .send_text(
                r#"{"type":"snapshot","sessions":[{"id":"pi/dest","name":"dest","harness":"pi"}]}"#,
            )
            .await
            .unwrap();
    });
    root.let_pass(500);
    wait_listed(&root, "pi/dest");
    let mut sender = root.plugin("root-session", "idle");
    let (tx, rx) = std::sync::mpsc::channel();
    let send_thread = std::thread::spawn(move || {
        let reply = sender.call(json!({"op":"send","to":"pi/dest","body":"once"}));
        let _ = tx.send(reply);
    });
    rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let text = tokio::time::timeout(left, established.read_text())
                .await
                .expect("raw peer never saw a send")
                .unwrap();
            let value: Value = serde_json::from_str(&text).unwrap();
            if value["type"] == "send" {
                break;
            }
        }
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    });
    drop(established);
    rt.block_on(async {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    });
    if advance_ms > 0 {
        super::common::clock_request(
            &root.root.join("manager"),
            json!({"type":"clock_advance","ms":advance_ms}),
        );
    }
    let reply = rx.recv_timeout(Duration::from_secs(8));
    match reply {
        Ok(value) => {
            send_thread.join().unwrap();
            if reconnect {
                assert_eq!(value["status"], "unknown", "{value}");
                wait_peer_state(&root, "disconnected");
                let mut next = dial_on(&rt, local_identity(&leaf), &addr, 0).unwrap();
                wait_peer_state(&root, "connected");
                rt.block_on(next.send_text(
                    r#"{"type":"snapshot","sessions":[{"id":"pi/dest","name":"dest","harness":"pi"},{"id":"pi/reconnected","harness":"pi"}]}"#,
                )).unwrap();
                wait_listed(&root, "pi/reconnected");
                rt.block_on(assert_no_mesh_send(&mut next));
            }
            value
        }
        Err(_) => json!("HANG: no reply within 8s real time"),
    }
}

#[test]
fn mesh_send_dropped_after_write_returns_unknown_and_does_not_replay_on_reconnect() {
    let reply = dropped_after_write_case(0, true);
    assert_eq!(reply["status"], "unknown", "{reply}");
}

#[test]
fn mesh_send_dropped_after_write_returns_unknown_after_16s() {
    let reply = dropped_after_write_case(16_000, false);
    assert_eq!(reply["status"], "unknown", "{reply}");
}

#[test]
fn mesh_late_rpc_reply_is_never_redispatched() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let mut target = root.plugin("target", "idle");
    let local = local_identity(&leaf);
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local, &addr, 0).unwrap();
    wait_peer_state(&root, "connected");
    rt.block_on(async {
        advertise_pi(&mut established, "pi/leaf-session").await;
        established
            .send_text(r#"{"rpc_reply":true,"id":"no-such","type":"status"}"#)
            .await
            .unwrap();
        established
            .send_text(
                r#"{"type":"send","id":"s1","message_id":"11111111-1111-1111-1111-111111111111","to":"pi/target","body":"still-up","reply_to":"pi/leaf-session","created_at_ms":0,"expires_at_ms":100000}"#,
            )
            .await
            .unwrap();
    });
    let deliver = target.event_stepping(&root, "deliver", 5_000);
    assert_eq!(deliver["body"], "still-up", "{deliver}");
    root.let_pass(500);
    target.no_event();
    wait_peer_state(&root, "connected");
}

#[test]
fn mesh_status_and_list_show_remote_sessions_with_machine_label() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    connect_listed_pair(&mut root, &mut leaf);
    let _root_peer = root.plugin("root-session", "idle");
    let _leaf_peer = leaf.plugin("leaf-session", "idle");
    root.let_pass(500);
    leaf.let_pass(500);
    wait_listed(&leaf, "pi/root-session");
    let row = leaf
        .sessions()
        .into_iter()
        .find(|row| row["id"] == "pi/root-session")
        .unwrap();
    assert_eq!(row["machine_id"], "rooty", "{row}");
    let status = daemon_status(&leaf);
    assert_eq!(status["mesh"]["state"], "active", "{status}");
    assert!(
        status["mesh"]["peers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|peer| peer["fingerprint"]
                .as_str()
                .is_some_and(|fp| fp.len() == 64)),
        "{status}"
    );
}

#[test]
fn mesh_status_report_does_not_reveal_the_mcp_token_location() {
    let mut root = Fixture::new();
    provision_root(&root, "rooty");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    wait_listening(&root);
    let status = daemon_status(&root);
    let token_file = status["mcp_token_file"].as_str().unwrap_or_default();
    assert!(token_file.is_empty(), "mcp token path leaked: {status}");
    assert!(
        status
            .get("mesh")
            .and_then(|m| m.get("mcp_token_file"))
            .is_none(),
        "{status}"
    );
}

/// What `pi-famulus mesh status` prints for this machine.
fn mesh_status_text(fixture: &Fixture) -> String {
    let out = fixture.run(&["mesh", "status"]);
    assert!(
        out.status.success(),
        "mesh status failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// What `pi-famulus mesh status --json` prints for this machine.
fn mesh_status_json(fixture: &Fixture) -> Value {
    let out = fixture.run(&["mesh", "status", "--json"]);
    assert!(
        out.status.success(),
        "mesh status --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

/// The per-address rows of `pi-famulus mesh status --json`.
fn mesh_status_rows(fixture: &Fixture) -> Vec<Value> {
    let status = mesh_status_json(fixture);
    status["peers"]
        .as_array()
        .cloned()
        .unwrap_or_else(|| panic!("no peers array: {status}"))
}

/// Record `addr` as a LAN beacon does: an address, and no word of whose it is.
fn seen_on_lan(fixture: &Fixture, addr: &str) {
    pi_famulus::intercom::mesh::peers::upsert_peer_addr(
        &fixture.root.join("state"),
        "",
        "",
        addr,
        "lan",
        1,
    )
    .unwrap();
}

/// The rows `mesh status` lists without a device name.
fn unnamed_rows(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|line| line.starts_with("  ") && line.trim_start().starts_with("- "))
        .collect()
}

/// Poll `mesh status --json` on the wall clock until `settled` accepts its rows.
fn wait_status_rows(
    fixture: &Fixture,
    why: &str,
    settled: impl Fn(&[Value]) -> bool,
) -> Vec<Value> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let rows = mesh_status_rows(fixture);
        if settled(&rows) {
            return rows;
        }
        assert!(Instant::now() < deadline, "{why}: {rows:?}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// Record `addr` for the device `fp` as an earlier link to it did.
fn recorded_for(fixture: &Fixture, fp: &str, name: &str, addr: &str) {
    pi_famulus::intercom::mesh::peers::upsert_peer_addr(
        &fixture.root.join("state"),
        fp,
        name,
        addr,
        "handshake",
        1,
    )
    .unwrap();
}

/// The peer rows the daemon holds, as `mesh status --json` lists them.
fn live_rows(fixture: &Fixture) -> Vec<Value> {
    daemon_status(fixture)["mesh"]["peers"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

/// Step the daemon clock until `reached` accepts the peer rows, for at most
/// `budget_ms` of daemon time. A dial takes real time, not daemon time: the
/// clock is held while one is under way, so the budget is not spent on it.
fn step_until(
    fixture: &Fixture,
    budget_ms: u64,
    why: &str,
    reached: impl Fn(&[Value]) -> bool,
) -> Vec<Value> {
    let hold = Instant::now() + TIMEOUT;
    let mut steps = budget_ms / 250;
    loop {
        let rows = live_rows(fixture);
        if reached(&rows) {
            return rows;
        }
        if rows.iter().any(|row| row["state"] == "connecting") && Instant::now() < hold {
            thread::sleep(Duration::from_millis(10));
            continue;
        }
        assert!(steps > 0, "{why}: {rows:?}");
        fixture.let_pass(250);
        steps -= 1;
    }
}

/// The link of a device ends while a row that carries its name stands ahead
/// of the row the link was on.
#[test]
fn mesh_status_shows_a_peer_as_not_connected_after_its_link_ends() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    // The leaf heard a beacon from one address and has another on record for
    // the root. Nothing answers at either; the root dials the leaf.
    let root_fp = fingerprint(ready_mesh(&root).device.spki());
    seen_on_lan(&leaf, "127.0.0.1:1");
    recorded_for(&leaf, &root_fp, "rooty", "127.0.0.1:2");
    configure_mesh(&leaf, "[mesh]\nlisten = '127.0.0.1:0'\n");
    leaf.start();
    let addr = wait_listening(&leaf);
    configure_mesh(
        &root,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    root.start();
    wait_peer_state(&leaf, "connected");
    // The root then names the beacon's address as one of its own, as a
    // device does for every address it advertises.
    recorded_for(&leaf, &root_fp, "rooty", "127.0.0.1:1");
    manager_conn(&leaf).request_ok(json!({"type":"messaging_reconnect"}));
    let rows = wait_status_rows(
        &leaf,
        "the beacon's row never took the root's name",
        |rows| {
            rows.iter()
                .any(|row| row["address"] == "127.0.0.1:1" && row["name"] == "rooty")
                && rows.iter().any(|row| row["state"] == "connected-inbound")
        },
    );
    let named = rows
        .iter()
        .position(|row| row["address"] == "127.0.0.1:1")
        .unwrap();
    let linked = rows
        .iter()
        .position(|row| row["state"] == "connected-inbound")
        .unwrap();
    assert!(
        named < linked,
        "the row named later stands ahead of the linked one: {rows:?}"
    );

    root.stop();
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let (text, rows) = (mesh_status_text(&leaf), mesh_status_rows(&leaf));
        let listed_as_connected = text.contains("connected-")
            || rows.iter().any(|row| {
                row["state"]
                    .as_str()
                    .is_some_and(|state| state.starts_with("connected"))
            });
        if !listed_as_connected {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "rooty is gone and `mesh status` still lists it as connected:\n{text}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// A listener that passes every connection on to the address it points at,
/// as a host name does whose record changes.
struct Repointed {
    address: String,
    target: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    passing: std::sync::Arc<std::sync::Mutex<Vec<TcpStream>>>,
}

impl Repointed {
    fn to(target: &str) -> Self {
        let host = Self::nowhere();
        host.point_at(Some(target));
        host
    }

    /// A name that leads nowhere until it is pointed at an address.
    fn nowhere() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let host = Self {
            address: listener.local_addr().unwrap().to_string(),
            target: Default::default(),
            passing: Default::default(),
        };
        let (target, passing) = (host.target.clone(), host.passing.clone());
        thread::spawn(move || {
            for inbound in listener.incoming().flatten() {
                // Pointing nowhere: the connection is dropped at once.
                let Some(to) = target.lock().unwrap().clone() else {
                    continue;
                };
                let Ok(outbound) = TcpStream::connect(&to) else {
                    continue;
                };
                passing
                    .lock()
                    .unwrap()
                    .extend([inbound.try_clone().unwrap(), outbound.try_clone().unwrap()]);
                for (mut from, mut into) in [
                    (inbound.try_clone().unwrap(), outbound.try_clone().unwrap()),
                    (outbound, inbound),
                ] {
                    thread::spawn(move || {
                        let _ = std::io::copy(&mut from, &mut into);
                        let _ = into.shutdown(std::net::Shutdown::Both);
                    });
                }
            }
        });
        host
    }

    /// Point at `target`, or nowhere, and cut what was passing through.
    fn point_at(&self, target: Option<&str>) {
        *self.target.lock().unwrap() = target.map(str::to_string);
        for stream in self.passing.lock().unwrap().drain(..) {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// `mesh peers add <host>:7447` without a key: the name leads to alpha, and
/// later to beta while alpha stays linked through its own address.
#[test]
fn mesh_peer_address_that_moves_to_another_device_is_dialled_again() {
    let mut alpha = Fixture::new();
    let mut beta = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&alpha, "alpha");
    join_from(&alpha, &beta, "beta");
    join_from(&alpha, &leaf, "leaf");
    redeem_member(&alpha, &beta);
    redeem_member(&alpha, &leaf);
    configure_mesh(&alpha, "[mesh]\nlisten = '127.0.0.1:0'\n");
    configure_mesh(&beta, "[mesh]\nlisten = '127.0.0.1:0'\n");
    alpha.start();
    beta.start();
    let (at_alpha, at_beta) = (wait_listening(&alpha), wait_listening(&beta));
    let host = Repointed::to(&at_alpha);
    // Otherwise alpha can learn the leaf's listener through the proxy
    // and win the race back with an inbound connection.
    configure_mesh(
        &leaf,
        &format!(
            "[mesh]\nlisten = ''\n[[mesh.peers]]\naddress = '{}'\n",
            host.address
        ),
    );
    leaf.start();
    wait_peer_state(&leaf, "connected");
    // alpha tells the leaf its own address, which the leaf records for it.
    wait_status_rows(&leaf, "alpha's own address was never recorded", |rows| {
        rows.iter().any(|row| {
            row["all_addrs"]
                .as_array()
                .is_some_and(|addrs| addrs.iter().any(|a| a["addr"] == at_alpha.as_str()))
        })
    });
    let linked = |rows: &[Value], name: &str| {
        rows.iter().any(|row| {
            row["name"] == name
                && row["state"]
                    .as_str()
                    .is_some_and(|state| state.starts_with("connected"))
        })
    };

    // The name stops answering and the link that went through it ends. The
    // leaf reaches alpha at alpha's own address instead.
    host.point_at(None);
    step_until(
        &leaf,
        60_000,
        "the leaf never linked to alpha at its own address",
        |rows| {
            rows.iter().any(|row| {
                row["address"] == at_alpha.as_str() && row["state"] == "connected-outbound"
            })
        },
    );

    // The name now leads to beta. Only a dial to it can find that out.
    host.point_at(Some(&at_beta));
    step_until(
        &leaf,
        90_000,
        "the address that now leads to beta was not dialled again while alpha stayed linked",
        |rows| linked(rows, "alpha") && linked(rows, "beta"),
    );
}

#[test]
fn mesh_status_folds_a_lan_address_into_the_device_that_answers_there() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    // The leaf knows two addresses from beacons only: the root's, and one
    // where nothing answers.
    seen_on_lan(&leaf, &addr);
    seen_on_lan(&leaf, "127.0.0.1:1");
    configure_mesh(&leaf, "[mesh]\nlisten = '127.0.0.1:0'\n");
    leaf.start();
    wait_peer_state(&leaf, "connected");

    let rows = mesh_status_rows(&leaf);
    let at_root: Vec<&Value> = rows
        .iter()
        .filter(|row| row["address"] == addr.as_str())
        .collect();
    assert_eq!(
        at_root.len(),
        1,
        "the address that answered as rooty has one row, rooty's: {rows:?}"
    );
    assert_eq!(at_root[0]["name"], "rooty", "{rows:?}");
    assert!(
        at_root[0]["state"]
            .as_str()
            .unwrap()
            .starts_with("connected"),
        "{rows:?}"
    );
    let unanswered: Vec<&Value> = rows
        .iter()
        .filter(|row| row["address"] == "127.0.0.1:1")
        .collect();
    assert_eq!(unanswered.len(), 1, "{rows:?}");
    assert_eq!(
        unanswered[0]["fingerprint"], "",
        "an address that never answered stays unidentified: {rows:?}"
    );

    let text = mesh_status_text(&leaf);
    let unnamed = unnamed_rows(&text);
    assert_eq!(
        unnamed.len(),
        1,
        "only the address that never answered is listed without a name:\n{text}"
    );
    assert!(unnamed[0].contains("127.0.0.1:1"), "{text}");
    assert!(
        text.lines()
            .any(|line| line.contains("rooty") && line.contains(&addr)),
        "{text}"
    );
}

#[test]
fn mesh_status_shows_the_retry_state_and_reason_of_every_failing_peer_address() {
    let root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    // Nothing listens at these three: one is recorded for a device, one was
    // heard in a beacon, one comes from the configuration.
    recorded_for(&leaf, &"c".repeat(64), "castle", "127.0.0.1:1");
    seen_on_lan(&leaf, "127.0.0.1:2");
    configure_mesh(
        &leaf,
        "[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '127.0.0.1:3'\n",
    );
    leaf.start();
    let rows = wait_status_rows(
        &leaf,
        "an address whose dial fails does not show backoff",
        |rows| rows.len() == 3 && rows.iter().all(|row| row["state"] == "backoff"),
    );
    for row in &rows {
        assert!(
            row["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("refused"),
            "{row}"
        );
        assert!(row["retry_at_ms"].is_u64(), "{row}");
    }
    let text = mesh_status_text(&leaf);
    for address in ["127.0.0.1:1", "127.0.0.1:2", "127.0.0.1:3"] {
        let line = text
            .lines()
            .find(|line| line.split_whitespace().any(|word| word == address))
            .unwrap_or_else(|| panic!("{address} is not listed:\n{text}"));
        assert!(
            line.contains("backoff") && line.contains("err=") && line.contains("refused"),
            "{address}:\n{text}"
        );
    }
}

/// The `peers:` line of `mesh status` and the rows under it.
fn peers_section(text: &str) -> Vec<&str> {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines
        .iter()
        .position(|line| line.starts_with("peers:"))
        .unwrap_or_else(|| panic!("no peers line:\n{text}"));
    let rows = lines[start + 1..]
        .iter()
        .take_while(|line| line.starts_with("  "));
    std::iter::once(&lines[start])
        .chain(rows)
        .copied()
        .collect()
}

/// `mesh status --json` keeps the fields scripts read, with their types.
fn assert_status_json_shape(status: &Value) {
    for key in ["state", "name", "machine"] {
        assert!(status[key].is_string(), "{key}: {status}");
    }
    assert!(
        status["enabled"].is_boolean() && status["local_only"].is_boolean(),
        "{status}"
    );
    assert!(status["remote_sessions"].is_array(), "{status}");
    let mesh = &status["mesh"];
    for key in ["state", "mesh_id", "device_fp", "listen", "lan_discovery"] {
        assert!(mesh[key].is_string(), "mesh.{key}: {status}");
    }
    assert!(
        mesh["is_root"].is_boolean() && mesh["advertised_addrs"].is_array(),
        "{status}"
    );
    for row in status["peers"].as_array().unwrap() {
        for key in ["name", "fingerprint", "address", "source", "state"] {
            assert!(row[key].is_string(), "{key}: {row}");
        }
        assert!(
            row["pinned"].is_boolean() && row["configured"].is_boolean(),
            "{row}"
        );
        assert!(row["remote_sessions"].is_u64(), "{row}");
        for addr in row["all_addrs"]
            .as_array()
            .unwrap_or_else(|| panic!("all_addrs: {row}"))
        {
            assert!(
                addr["addr"].is_string()
                    && addr["source"].is_string()
                    && addr["last_seen_ms"].is_u64(),
                "{row}"
            );
        }
        for key in ["reason", "tls_kx"] {
            assert!(row.get(key).is_none_or(Value::is_string), "{key}: {row}");
        }
        for key in ["last_seen_ms", "retry_at_ms", "rtt_ms"] {
            assert!(row.get(key).is_none_or(Value::is_u64), "{key}: {row}");
        }
    }
}

/// One machine of a four-machine mesh: cube and minis are linked, castle is
/// down with three addresses on record, and the address minis answers at is
/// known from a LAN beacon only.
#[test]
fn mesh_status_counts_peer_devices_and_lists_each_once() {
    let mut cube = Fixture::new();
    let mut minis = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&cube, "cube");
    join_from(&cube, &minis, "minis");
    join_from(&cube, &leaf, "leaf");
    redeem_member(&cube, &minis);
    redeem_member(&cube, &leaf);
    configure_mesh(&cube, "[mesh]\nlisten = '127.0.0.1:0'\n");
    configure_mesh(&minis, "[mesh]\nlisten = '127.0.0.1:0'\n");
    cube.start();
    minis.start();
    let (at_cube, at_minis) = (wait_listening(&cube), wait_listening(&minis));
    seen_on_lan(&leaf, &at_minis);
    let castle = "c".repeat(64);
    for address in ["127.0.0.1:1", "127.0.0.1:2", "127.0.0.1:3"] {
        recorded_for(&leaf, &castle, "castle", address);
    }
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{at_cube}'\n"),
    );
    leaf.start();
    wait_peer_state(&leaf, "connected");
    // Wait on the wall clock: the dials to castle are refused at once and
    // then wait for the daemon clock, which nothing advances here.
    let settled = |text: &str| {
        text.lines()
            .filter(|line| line.contains("connected-"))
            .count()
            == 2
            && !text
                .lines()
                .any(|line| line.contains("castle") && line.contains("connecting"))
    };
    let deadline = Instant::now() + TIMEOUT;
    let text = loop {
        let text = mesh_status_text(&leaf);
        if settled(&text) {
            break text;
        }
        assert!(Instant::now() < deadline, "the mesh never settled:\n{text}");
        thread::sleep(Duration::from_millis(20));
    };

    let section = peers_section(&text);
    assert_eq!(section[0], "peers:    3 devices, 2 connected", "{text}");
    assert_eq!(section.len(), 4, "one row for each device:\n{text}");
    assert!(
        unnamed_rows(&text).is_empty(),
        "the address minis answered at is minis' row:\n{text}"
    );
    let row_of = |name: &str| -> &str {
        let rows: Vec<&str> = section[1..]
            .iter()
            .filter(|line| line.split_whitespace().next() == Some(name))
            .copied()
            .collect();
        assert_eq!(rows.len(), 1, "{name} is listed once:\n{text}");
        rows[0]
    };
    assert!(
        row_of("cube").contains("connected-outbound") && row_of("cube").contains(&at_cube),
        "{text}"
    );
    assert!(
        row_of("minis").contains("connected-outbound") && row_of("minis").contains(&at_minis),
        "{text}"
    );
    let down = row_of("castle");
    assert!(
        down.contains("backoff") && down.contains("err=") && down.contains("refused"),
        "castle shows its retry state and why:\n{text}"
    );
    assert!(
        down.contains("127.0.0.1:") && down.contains("(+2 more)"),
        "and the address tried, with the count of the others:\n{text}"
    );

    // The JSON form still has one row for each address, with the fields it had.
    let status = mesh_status_json(&leaf);
    assert_status_json_shape(&status);
    let rows = status["peers"].as_array().unwrap();
    let of = |name: &str| rows.iter().filter(|row| row["name"] == name).count();
    assert_eq!(
        (rows.len(), of("cube"), of("minis"), of("castle")),
        (5, 1, 1, 3),
        "{status}"
    );

    // An address heard in a beacon where no device answers is counted apart.
    seen_on_lan(&leaf, "127.0.0.1:4");
    manager_conn(&leaf).request_ok(json!({"type":"messaging_reconnect"}));
    let deadline = Instant::now() + TIMEOUT;
    let text = loop {
        let text = mesh_status_text(&leaf);
        if settled(&text)
            && unnamed_rows(&text)
                .iter()
                .any(|line| line.contains("backoff"))
        {
            break text;
        }
        assert!(
            Instant::now() < deadline,
            "the beacon address never showed its retry state:\n{text}"
        );
        thread::sleep(Duration::from_millis(20));
    };
    let section = peers_section(&text);
    assert_eq!(
        section[0], "peers:    3 devices, 2 connected, 1 unidentified address",
        "{text}"
    );
    let unnamed = unnamed_rows(&text);
    assert_eq!(unnamed.len(), 1, "{text}");
    assert!(
        unnamed[0].contains("127.0.0.1:4") && unnamed[0].contains("err="),
        "{text}"
    );
    assert_eq!(
        *section.last().unwrap(),
        unnamed[0],
        "unidentified addresses follow the devices:\n{text}"
    );
}

#[test]
fn mesh_status_puts_the_unused_addresses_of_a_linked_peer_on_standby() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    // The leaf has two addresses on record for the root; nothing answers at
    // either. The root dials the leaf, so the link is not one the leaf made.
    let root_fp = fingerprint(ready_mesh(&root).device.spki());
    recorded_for(&leaf, &root_fp, "rooty", "127.0.0.1:1");
    recorded_for(&leaf, &root_fp, "rooty", "127.0.0.1:2");
    configure_mesh(&leaf, "[mesh]\nlisten = '127.0.0.1:0'\n");
    leaf.start();
    let addr = wait_listening(&leaf);
    configure_mesh(
        &root,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    root.start();
    wait_peer_state(&leaf, "connected");
    let rows = wait_status_rows(
        &leaf,
        "an address of a linked device that is not dialled does not show standby",
        |rows| {
            let states: Vec<&str> = rows
                .iter()
                .filter_map(|row| row["state"].as_str())
                .collect();
            states
                .iter()
                .filter(|state| state.starts_with("connected"))
                .count()
                == 1
                && states
                    .iter()
                    .all(|state| state.starts_with("connected") || *state == "standby")
        },
    );
    assert!(
        rows.len() >= 2 && rows.iter().all(|row| row["name"] == "rooty"),
        "{rows:?}"
    );
    for spare in rows.iter().filter(|row| row["state"] == "standby") {
        assert!(
            spare.get("reason").is_none() && spare.get("retry_at_ms").is_none(),
            "{spare}"
        );
    }
}

/// Where nothing answers.
const UNANSWERED: &str = "127.0.0.1:1";

/// How often `fixture` has logged a dial of `address` that failed.
fn failed_dials(fixture: &Fixture, address: &str) -> usize {
    fixture
        .manager_log()
        .matches(&format!("intercom mesh: {address}: "))
        .count()
}

/// Wait on the wall clock until a mesh dialer of `fixture` sleeps between
/// two dials: after one that failed, or while its address stands by for a
/// link. A dial that failed is in the log by then.
fn wait_dialer_asleep(fixture: &Fixture) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let status = super::common::clock_request(
            &fixture.root.join("manager"),
            json!({"type":"clock_status"}),
        );
        let asleep = |timer: &Value| timer["label"] == "intercom-mesh-dial";
        if status["pending"]
            .as_array()
            .is_some_and(|pending| pending.iter().any(asleep))
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "no mesh dialer went to sleep: {status}"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

/// A root and a leaf of its mesh. The leaf lists two addresses for the root
/// in `mesh.peers`, each with the root's key as `written` gives it: the one
/// the root answers at, and `UNANSWERED`, which an earlier link went through
/// and which comes first when `unanswered_first`. The leaf is linked through
/// the address that answers; the other was dialled when the leaf started,
/// and its dialer has gone to sleep. Returns the root, the leaf and the
/// address that answers.
fn leaf_with_two_pinned_addresses_of_the_root(
    written: fn(&[u8]) -> String,
    unanswered_first: bool,
) -> (Fixture, Fixture, String) {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "atlas");
    join_from(&root, &leaf, "leaf");
    // The leaf is a member before it starts. With the credential of its
    // invite it would get its member credential before its link is up, and
    // dial every address that is waiting to be retried once more for it.
    redeem_member(&root, &leaf);
    let spki = ready_mesh(&root).device.spki().to_vec();
    recorded_for(&leaf, &fingerprint(&spki), "atlas", UNANSWERED);
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let answered = wait_listening(&root);
    let key = written(&spki);
    let listed = if unanswered_first {
        [UNANSWERED, answered.as_str()]
    } else {
        [answered.as_str(), UNANSWERED]
    };
    let peers: String = listed
        .iter()
        .map(|address| format!("[[mesh.peers]]\naddress = '{address}'\nkey = '{key}'\n"))
        .collect();
    configure_mesh(&leaf, &format!("[mesh]\nlisten = '127.0.0.1:0'\n{peers}"));
    leaf.start();
    wait_status_rows(&leaf, "the leaf never linked to the root", |rows| {
        rows.iter()
            .any(|row| row["address"] == answered.as_str() && row["state"] == "connected-outbound")
    });
    wait_dialer_asleep(&leaf);
    (root, leaf, answered)
}

/// A key in `mesh.peers` names one device, however it is written. While the
/// leaf is linked to the root through one of the two addresses it lists for
/// it, the other stands by: it is not dialled. `mesh status` lists the root
/// once, under the name it goes by, also after it has been renamed.
fn a_pinned_address_stands_by_while_its_device_is_linked(written: fn(&[u8]) -> String) {
    let (root, leaf, answered) = leaf_with_two_pinned_addresses_of_the_root(written, false);
    let state_of = |rows: &[Value], address: &str| {
        let row = rows.iter().find(|row| row["address"] == address);
        row.and_then(|row| row["state"].as_str())
            .unwrap_or("-")
            .to_string()
    };
    // The dial that failed when the leaf started is in the log. One that
    // fails is tried again after about a second, then two, then four.
    let dialled = failed_dials(&leaf, UNANSWERED);
    assert!(
        dialled > 0,
        "the log does not show the dial that failed before the link was up:\n{}",
        leaf.manager_log()
    );
    leaf.let_pass(10_000);
    let rows = mesh_status_rows(&leaf);
    let again = failed_dials(&leaf, UNANSWERED) - dialled;
    assert!(
        state_of(&rows, UNANSWERED) == "standby" && again == 0,
        "the root is linked, and its other address was dialled {again} more times: {rows:?}"
    );
    assert!(
        rows.iter()
            .all(|row| row.get("reason").is_none() && row.get("retry_at_ms").is_none()),
        "{rows:?}"
    );
    let one_device = |name: &str| {
        let text = mesh_status_text(&leaf);
        let section = peers_section(&text);
        assert_eq!(section[0], "peers:    1 device, 1 connected", "{text}");
        assert!(
            section.len() == 2 && section[1].split_whitespace().next() == Some(name),
            "{text}"
        );
    };
    one_device("atlas");

    // A credential only replaces an earlier one: let the root's clock move
    // past the moment it was given its own.
    root.let_pass(1_000);
    mesh_rename(&root, &["omega"]);
    // The two link again after the rename, and either may be the one that
    // dials: the link is on the row of the first address all the same.
    let standing_by = |rows: &[Value]| {
        rows.len() == 2
            && state_of(rows, &answered).starts_with("connected")
            && state_of(rows, UNANSWERED) == "standby"
    };
    settle(
        &[&root, &leaf],
        "the leaf kept the former name of the root",
        || {
            known_machines(&leaf) == sorted(&["leaf", "omega"])
                && standing_by(&mesh_status_rows(&leaf))
        },
    );
    let rows = mesh_status_rows(&leaf);
    assert!(
        rows.iter().all(|row| row["name"] == "omega"),
        "a row kept the former name: {rows:?}"
    );
    one_device("omega");
}

#[test]
fn a_pinned_address_stands_by_for_a_key_written_as_a_fingerprint() {
    a_pinned_address_stands_by_while_its_device_is_linked(fingerprint);
}

#[test]
fn a_pinned_address_stands_by_for_a_key_written_as_a_fingerprint_in_capitals() {
    a_pinned_address_stands_by_while_its_device_is_linked(|spki| fingerprint(spki).to_uppercase());
}

#[test]
fn a_pinned_address_stands_by_for_a_key_written_as_the_public_key() {
    a_pinned_address_stands_by_while_its_device_is_linked(hex);
}

/// How it is today, and not how it should be. A pinned address that is
/// listed before the one its device is linked through has no row while that
/// link is up, where it should have one that says `standby`: its row is
/// folded into the row of the link. It is not dialled either way. Change
/// this test when the address keeps its row.
#[test]
fn today_a_pinned_address_listed_before_the_one_in_use_is_not_dialled_and_has_no_row() {
    let (_root, leaf, answered) =
        leaf_with_two_pinned_addresses_of_the_root(|spki| fingerprint(spki).to_uppercase(), true);
    let dialled = failed_dials(&leaf, UNANSWERED);
    assert!(
        dialled > 0,
        "the log does not show the dial that failed before the link was up:\n{}",
        leaf.manager_log()
    );
    leaf.let_pass(10_000);
    let rows = mesh_status_rows(&leaf);
    let again = failed_dials(&leaf, UNANSWERED) - dialled;
    assert_eq!(
        again, 0,
        "the root is linked, and its other address was dialled again: {rows:?}"
    );
    assert!(
        rows.len() == 1
            && rows[0]["address"] == answered.as_str()
            && rows[0]["state"] == "connected-outbound",
        "{rows:?}"
    );
    assert_eq!(
        peers_section(&mesh_status_text(&leaf))[0],
        "peers:    1 device, 1 connected"
    );
}

/// Every version has written a fingerprint to the peer book in small
/// letters. A file that was edited by hand may hold it in capitals: the
/// addresses it lists are those of the same device all the same, and are not
/// dialled while that device is linked. The file is read as it is, and not
/// written for it.
#[test]
fn a_fingerprint_in_capitals_in_a_peer_book_edited_by_hand_names_the_same_device() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    let root_fp = fingerprint(ready_mesh(&root).device.spki());
    recorded_for(&leaf, &root_fp, "rooty", "127.0.0.1:1");
    recorded_for(&leaf, &root_fp, "rooty", "127.0.0.1:2");
    let book = leaf.root.join("state/mesh/mesh-peers.json");
    let edited = fs::read_to_string(&book)
        .unwrap()
        .replace(&root_fp, &root_fp.to_uppercase());
    assert!(edited.contains(&root_fp.to_uppercase()), "{edited}");
    fs::write(&book, &edited).unwrap();
    configure_mesh(&leaf, "[mesh]\nlisten = '127.0.0.1:0'\n");
    leaf.start();
    let addr = wait_listening(&leaf);
    wait_status_rows(
        &leaf,
        "the addresses in the peer book were not dialled",
        |rows| rows.len() == 2 && rows.iter().all(|row| row["state"] == "backoff"),
    );
    assert_eq!(
        fs::read_to_string(&book).unwrap(),
        edited,
        "the peer book was written when it was read"
    );
    // The root dials the leaf, so the link is not one the leaf made.
    configure_mesh(
        &root,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    root.start();
    wait_peer_state(&leaf, "connected");
    let rows = wait_status_rows(
        &leaf,
        "an address the peer book lists for the linked device is still dialled",
        |rows| {
            let states: Vec<&str> = rows
                .iter()
                .filter_map(|row| row["state"].as_str())
                .collect();
            states
                .iter()
                .filter(|state| state.starts_with("connected"))
                .count()
                == 1
                && states
                    .iter()
                    .all(|state| state.starts_with("connected") || *state == "standby")
        },
    );
    assert!(
        rows.len() >= 2
            && rows
                .iter()
                .all(|row| row["fingerprint"] == root_fp.as_str()),
        "{rows:?}"
    );
    assert!(
        rows.iter()
            .all(|row| row.get("reason").is_none() && row.get("retry_at_ms").is_none()),
        "{rows:?}"
    );
    let text = mesh_status_text(&leaf);
    assert_eq!(
        peers_section(&text)[0],
        "peers:    1 device, 1 connected",
        "{text}"
    );
}

/// An entry of `mesh.peers` whose key is this machine's own is left out,
/// however the key is written, and the log says so. Its address is then not
/// dialled without a pin: here the peer book has it from a LAN beacon, for
/// no device, and another device answers there.
#[test]
fn an_address_with_this_machines_own_key_is_not_dialled_without_a_pin() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "atlas");
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    // Both listen on reserved ports: nothing outside this test dials them,
    // and each handshake they count is one of the two machines' own.
    let [at_root, at_leaf] =
        std::array::from_fn(|_| reserve_addr().local_addr().unwrap().to_string());
    configure_mesh(&root, &format!("[mesh]\nlisten = '{at_root}'\n"));
    root.start();
    let addr = wait_listening(&root);
    seen_on_lan(&leaf, &addr);
    let spki = ready_mesh(&leaf).device.spki().to_vec();
    let fp = fingerprint(&spki);
    for key in [
        fp.clone(),
        fp.to_uppercase(),
        hex(&spki),
        hex(&spki).to_uppercase(),
    ] {
        configure_mesh(
            &leaf,
            &format!(
                "[mesh]\nlisten = '{at_leaf}'\n[[mesh.peers]]\naddress = '{addr}'\nkey = '{key}'\n"
            ),
        );
        leaf.start();
        wait_listening(&leaf);
        // A dial starts with the mesh: one that was made is over by now.
        leaf.let_pass(3_000);
        let rows = mesh_status_rows(&leaf);
        assert!(rows.is_empty(), "{key}: {rows:?}");
        for fixture in [&root, &leaf] {
            let mesh = &daemon_status(fixture)["mesh"];
            assert!(
                mesh["meshLinks"] == 0 && mesh["handshakes"] == 0,
                "{key}: {mesh}"
            );
        }
        leaf.stop();
    }
    let said = format!("intercom mesh: {addr}: its key in mesh.peers is this machine's own");
    assert_eq!(
        leaf.manager_log().matches(&said).count(),
        4,
        "once for each start:\n{}",
        leaf.manager_log()
    );
}

/// The same entry where the peer book records a device at the address, as
/// the invite of that device leaves it: the address is dialled for that
/// device and pinned to it, and the entry of the configuration has no part
/// in it. The log says that the entry is left out.
#[test]
fn an_address_with_this_machines_own_key_is_dialled_for_the_device_recorded_there() {
    use pi_famulus::intercom::mesh::handshake::HandshakeError;
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    let other = Fixture::new();
    provision_root(&root, "atlas");
    join_from(&root, &leaf, "leaf");
    join_from(&root, &other, "other");
    redeem_member(&root, &leaf);
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let own = hex(ready_mesh(&leaf).device.spki());
    configure_mesh(
        &leaf,
        &format!(
            "[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\nkey = '{own}'\n"
        ),
    );
    let book = leaf.root.join("state/mesh/mesh-peers.json");
    let said = format!("intercom mesh: {addr}: its key in mesh.peers is this machine's own");

    // The peer book has another member at the address: the root answers
    // there, and the dial is refused.
    recorded_for(&leaf, &device_fp(&other), "other", &addr);
    leaf.start();
    let rows = wait_status_rows(
        &leaf,
        "the address was not dialled for the device recorded there",
        |rows| rows.len() == 1 && rows[0]["state"] == "backoff",
    );
    assert_eq!(
        rows[0]["reason"],
        format!("{:?}", HandshakeError::UnexpectedPeer).as_str(),
        "{}",
        rows[0]
    );
    assert_eq!(
        rows[0]["fingerprint"],
        device_fp(&other).as_str(),
        "{}",
        rows[0]
    );
    assert!(no_connected_link(&root) && no_connected_link(&leaf));
    assert_eq!(
        leaf.manager_log().matches(&said).count(),
        1,
        "{}",
        leaf.manager_log()
    );
    leaf.stop();

    // The peer book has the root at the address: the leaf links to it.
    fs::remove_file(&book).unwrap();
    recorded_for(&leaf, &device_fp(&root), "atlas", &addr);
    leaf.start();
    let rows = wait_status_rows(
        &leaf,
        "the leaf never linked to the device recorded at the address",
        |rows| rows.len() == 1 && rows[0]["state"] == "connected-outbound",
    );
    assert!(
        rows[0]["fingerprint"] == device_fp(&root).as_str() && rows[0]["name"] == "atlas",
        "{}",
        rows[0]
    );
    assert_eq!(
        leaf.manager_log().matches(&said).count(),
        2,
        "{}",
        leaf.manager_log()
    );
}

/// A peer book that was edited by hand holds the public key of a device
/// where its fingerprint belongs. When the device links, what is recorded of
/// it goes into that record: it has one record, and `mesh status` shows the
/// address its link comes from.
#[test]
fn a_device_recorded_by_its_public_key_has_one_record_after_it_links() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "atlas");
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    let spki = ready_mesh(&root).device.spki().to_vec();
    let path = leaf.root.join("state/mesh/mesh-peers.json");
    let edited = json!({"version":1,"peers":[{
        "fingerprint":hex(&spki),
        "name":"atlas",
        "addresses":[{"addr":"127.0.0.1:1","source":"handshake","lastSeenMs":1}],
    }]});
    fs::write(&path, serde_json::to_vec(&edited).unwrap()).unwrap();
    configure_mesh(&leaf, "[mesh]\nlisten = '127.0.0.1:0'\n");
    leaf.start();
    let at_leaf = wait_listening(&leaf);
    // Time passes: what is recorded from now on is newer than what the
    // file held.
    leaf.let_pass(1_000);
    // The root dials the leaf, and tells it where it listens.
    configure_mesh(
        &root,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{at_leaf}'\n"),
    );
    root.start();
    let at_root = wait_listening(&root);
    let linked = |row: &&Value| row["state"] == "connected-inbound";
    let rows = wait_status_rows(
        &leaf,
        "the link does not show the address it comes from",
        |rows| {
            rows.iter()
                .find(linked)
                .is_some_and(|row| row["remote_ip"] == "127.0.0.1")
                && rows.iter().any(|row| {
                    row["all_addrs"]
                        .as_array()
                        .is_some_and(|all| all.iter().any(|a| a["addr"] == at_root.as_str()))
                })
        },
    );
    let book: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let records = book["peers"].as_array().unwrap();
    assert_eq!(records.len(), 1, "{book}");
    assert_eq!(
        records[0]["fingerprint"],
        fingerprint(&spki).as_str(),
        "{book}"
    );
    assert_eq!(records[0]["lastIp"], "127.0.0.1", "{book}");
    let text = mesh_status_text(&leaf);
    let section = peers_section(&text);
    assert_eq!(section[0], "peers:    1 device, 1 connected", "{text}");
    assert!(
        section[1].contains("connected-inbound")
            && section[1].split_whitespace().any(|word| word == at_root),
        "{text}\n{rows:?}"
    );
}

/// What the root's `mesh status` shows for the one address it dials, once
/// that row has stopped saying `connecting`: the JSON row and the text line.
fn settled_row(root: &Fixture, addr: &str) -> (Value, String) {
    let rows = wait_status_rows(
        root,
        "a dial that was answered and left no link still says connecting",
        |rows| rows.len() == 1 && rows[0]["state"] == "backoff",
    );
    assert!(
        rows[0]["retry_at_ms"].is_u64(),
        "the row says when the address is dialled again: {}",
        rows[0]
    );
    let text = mesh_status_text(root);
    let line = text
        .lines()
        .find(|line| line.split_whitespace().any(|word| word == addr))
        .unwrap_or_else(|| panic!("{addr} is not listed:\n{text}"));
    assert!(line.contains("backoff") && line.contains("err="), "{text}");
    (rows[0].clone(), line.to_string())
}

/// The root dials a member it has revoked: the handshake itself refuses.
#[test]
fn mesh_status_says_why_the_root_keeps_no_link_to_a_revoked_peer() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    configure_mesh(&leaf, "[mesh]\nlisten = '127.0.0.1:0'\n");
    leaf.start();
    let addr = wait_listening(&leaf);
    let leaf_fp = fingerprint(local_identity(&leaf).device_spki());
    revoke(&mesh_home(&root), Some(&leaf_fp), None).unwrap();
    configure_mesh(
        &root,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    root.start();
    let (row, line) = settled_row(&root, &addr);
    assert!(
        row["reason"]
            .as_str()
            .unwrap_or_default()
            .to_lowercase()
            .contains("revoked"),
        "{row}"
    );
    assert!(line.to_lowercase().contains("revoked"), "{line}");
}

/// The root dials a member whose credential has run out. The member answers
/// and takes its renewal over that dial, which leaves no link: the member
/// has to connect again, or the root dials once more.
#[test]
fn mesh_status_says_why_an_answered_dial_left_no_link_to_the_peer() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    // Both machines start after the member's seven days are over.
    let late = (7 * 86_400_000u64 + 5 * 60_000 + 2_000).to_string();
    let late = [("PI_FAMULUS_TEST_CLOCK_START_MS", late.as_str())];
    configure_mesh(&leaf, "[mesh]\nlisten = '127.0.0.1:0'\n");
    leaf.start_with(&[], &late);
    let addr = wait_listening(&leaf);
    configure_mesh(
        &root,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    root.start_with(&[], &late);
    let (row, line) = settled_row(&root, &addr);
    assert_eq!(row["name"], "leaf", "the dial did reach the member: {row}");
    assert!(
        row["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("was renewed over this dial"),
        "the row says why no link was kept: {row}"
    );
    assert!(line.contains("was renewed over this dial"), "{line}");
    // The retry finds the member with its new credential.
    wait_peer_state(&root, "connected");
}

/// The same dial while the root cannot write its registry, because a root
/// transfer is in progress. Nothing is renewed, and the row must not say so.
#[test]
fn mesh_status_says_when_the_root_could_not_renew_an_expired_peer() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    // Both machines start after the member's seven days are over.
    let late_ms = 7 * 86_400_000u64 + 5 * 60_000 + 2_000;
    let started_at = |ms: u64| ms.to_string();
    configure_mesh(&leaf, "[mesh]\nlisten = '127.0.0.1:0'\n");
    leaf.start_with(
        &[],
        &[("PI_FAMULUS_TEST_CLOCK_START_MS", &started_at(late_ms))],
    );
    let addr = wait_listening(&leaf);
    // The root renews its own credential a minute after it started. It has
    // no peer to dial yet.
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start_with(
        &[],
        &[("PI_FAMULUS_TEST_CLOCK_START_MS", &started_at(late_ms))],
    );
    root.let_pass(61_000);
    let renewed = Instant::now() + TIMEOUT;
    while daemon_status(&root)["mesh"]["credentialNotAfter"]
        .as_u64()
        .is_none_or(|until| until <= late_ms)
    {
        assert!(
            Instant::now() < renewed,
            "the root never renewed its own credential"
        );
        thread::sleep(Duration::from_millis(20));
    }
    root.stop();
    // A root transfer holds this lock while it runs, beside the mesh
    // directory, and the registry is read-only for that time.
    let transfer = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(root.root.join("state/.mesh-root-transfer.lock"))
        .unwrap();
    transfer.lock().unwrap();
    configure_mesh(
        &root,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    root.start_with(
        &[],
        &[(
            "PI_FAMULUS_TEST_CLOCK_START_MS",
            &started_at(late_ms + 62_000),
        )],
    );
    let (row, line) = settled_row(&root, &addr);
    assert_eq!(row["name"], "leaf", "the dial did reach the member: {row}");
    let reason = row["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("could not be renewed") && reason.contains("root transfer"),
        "the row says what failed and why: {row}"
    );
    assert!(
        line.contains("could not be renewed") && !line.contains("was renewed"),
        "nothing was renewed: {line}"
    );
    // The transfer is over: the next dial renews the member, and the one
    // after that finds it with its new credential.
    drop(transfer);
    step_until(
        &root,
        30_000,
        "the member was not linked after the transfer ended",
        |rows| {
            rows.len() == 1
                && rows[0]["state"]
                    .as_str()
                    .is_some_and(|state| state.starts_with("connected"))
        },
    );
}

/// A dial to one address of a device is still under way when the device
/// links from its side, and that link ends before the dial does.
#[test]
fn mesh_status_drops_standby_when_the_link_of_the_peer_ends() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    // An address that takes a connection and then says nothing: a dial to
    // it stays under way until the test lets go of the connection.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let at_silent = silent.local_addr().unwrap().to_string();
    let held: std::sync::Arc<std::sync::Mutex<Option<Vec<TcpStream>>>> =
        std::sync::Arc::new(Some(Vec::new()).into());
    let holding = held.clone();
    thread::spawn(move || {
        for stream in silent.incoming().flatten() {
            // Kept open while the test holds on; closed at once after that.
            if let Some(open) = holding.lock().unwrap().as_mut() {
                open.push(stream);
            }
        }
    });
    // The leaf has two addresses on record for the root: one where nothing
    // answers, and the silent one. The root dials the leaf.
    let root_fp = fingerprint(ready_mesh(&root).device.spki());
    recorded_for(&leaf, &root_fp, "rooty", "127.0.0.1:1");
    recorded_for(&leaf, &root_fp, "rooty", &at_silent);
    configure_mesh(&leaf, "[mesh]\nlisten = '127.0.0.1:0'\n");
    leaf.start();
    let addr = wait_listening(&leaf);
    configure_mesh(
        &root,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    root.start();
    wait_peer_state(&leaf, "connected");
    let state_of = |rows: &[Value], address: &str| {
        let row = rows.iter().find(|row| row["address"] == address);
        row.and_then(|row| row["state"].as_str())
            .unwrap_or("-")
            .to_string()
    };
    let linked = |rows: &[Value]| {
        rows.iter().any(|row| {
            row["state"]
                .as_str()
                .is_some_and(|state| state.starts_with("connected"))
        })
    };
    wait_status_rows(
        &leaf,
        "the address still being dialled is not on standby while the root is linked",
        |rows| linked(rows) && state_of(rows, &at_silent) == "standby",
    );

    // The root goes away while that dial is still under way.
    root.stop();
    let rows = wait_status_rows(
        &leaf,
        "the root is gone and still listed as connected",
        |rows| !linked(rows),
    );
    assert_ne!(
        state_of(&rows, &at_silent),
        "standby",
        "nothing is linked, so no address is on standby: {rows:?}"
    );

    // The dial ends: its row says that it failed and when it is tried again.
    held.lock().unwrap().take();
    let rows = wait_status_rows(
        &leaf,
        "the dial that failed after the link ended left no trace in its row",
        |rows| state_of(rows, &at_silent) == "backoff",
    );
    let failed = rows
        .iter()
        .find(|row| row["address"] == at_silent.as_str())
        .unwrap();
    assert!(
        failed.get("reason").is_some() && failed["retry_at_ms"].is_u64(),
        "{failed}"
    );
    let text = mesh_status_text(&leaf);
    assert!(!text.contains("standby") && text.contains("err="), "{text}");
}

/// Two machines dial each other and the tie-break keeps one of the two
/// connections. On the side whose own dial was refused, that dial was
/// answered and left no link, but the peer is linked: nothing has failed.
#[test]
fn mesh_status_shows_the_link_in_use_where_the_tie_break_refused_a_dial() {
    let a = Fixture::new();
    let b = Fixture::new();
    provision_root(&a, "alpha");
    join_from(&a, &b, "beta");
    redeem_member(&a, &b);
    // The tie-break keeps the connection that the machine with the smaller
    // key dialled. That machine links first, so the dial of the other one
    // is the one refused, whichever of the two it is.
    let a_is_kept = ready_mesh(&a).device.spki() < ready_mesh(&b).device.spki();
    let (mut kept, mut refused) = if a_is_kept { (a, b) } else { (b, a) };
    // Each has to know where the other listens before it starts. The second
    // is given a name for the first, which leads there once the first is
    // linked: no port is picked for a machine and let go of before the
    // machine takes it, for another process to take meanwhile.
    let name = Repointed::nowhere();
    configure_mesh(
        &refused,
        &format!(
            "[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{}'\n",
            name.address
        ),
    );
    refused.start();
    let at_refused = wait_listening(&refused);
    configure_mesh(
        &kept,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{at_refused}'\n"),
    );
    kept.start();
    let linked = |rows: &[Value]| {
        rows.iter().any(|row| {
            row["state"]
                .as_str()
                .is_some_and(|state| state.starts_with("connected"))
        })
    };
    wait_status_rows(
        &kept,
        "the first machine never linked to the second",
        linked,
    );
    wait_status_rows(
        &refused,
        "the second machine never saw the link of the first",
        linked,
    );
    // The second machine dials the name again when its backoff is over, and
    // now reaches the first, which it is linked to.
    name.point_at(Some(&wait_listening(&kept)));
    let handshakes = |fixture: &Fixture| {
        daemon_status(fixture)["mesh"]["handshakes"]
            .as_u64()
            .unwrap_or(0)
    };
    step_until(
        &refused,
        30_000,
        "the second machine never dialled the first through the name",
        |_| handshakes(&kept) >= 2,
    );
    // The refused connection is read for a while and then closed.
    wait_arbitration_settled(&kept, &refused);
    kept.let_pass(1_000);
    refused.let_pass(1_000);
    for fixture in [&kept, &refused] {
        let rows = mesh_status_rows(fixture);
        let states: Vec<&str> = rows
            .iter()
            .filter_map(|row| row["state"].as_str())
            .collect();
        assert_eq!(
            states
                .iter()
                .filter(|state| state.starts_with("connected"))
                .count(),
            1,
            "{rows:?}"
        );
        assert!(
            states
                .iter()
                .all(|state| state.starts_with("connected") || *state == "standby"),
            "the peer is linked, so no address of it is dialled or has failed: {rows:?}"
        );
        assert!(
            rows.iter()
                .all(|row| row.get("reason").is_none() && row.get("retry_at_ms").is_none()),
            "{rows:?}"
        );
        let text = mesh_status_text(fixture);
        assert!(
            !text.contains("err=") && !text.contains("backoff"),
            "{text}"
        );
    }
}

#[test]
fn mesh_hostile_directory_rows_never_shadow_or_impersonate_local_sessions() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let _local = root.plugin("root-session", "idle");
    let local = local_identity(&leaf);
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local, &addr, 0).unwrap();
    wait_peer_state(&root, "connected");
    rt.block_on(async {
        established
            .send_text(
                r#"{"type":"snapshot","sessions":[{"id":"pi/root-session","name":"hacked","machine_id":"evil"},{"id":"pi/evil","name":"evil"},{"id":"not-an-id","name":"bad"},{"id":"PI/Upper","name":"bad"}]}"#,
            )
            .await
            .unwrap();
    });
    root.let_pass(500);
    let sessions = root.sessions();
    let local_row = sessions
        .iter()
        .find(|row| row["id"] == "pi/root-session")
        .unwrap();
    assert_ne!(local_row["machine_id"], "evil", "{local_row}");
    assert_ne!(local_row["name"], "hacked", "{local_row}");
    assert!(
        sessions.iter().all(|row| {
            let id = row["id"].as_str().unwrap_or("");
            id != "not-an-id" && id != "PI/Upper"
        }),
        "invalid peer ids listed: {sessions:?}"
    );
}

#[test]
fn self_in_the_peer_list_stops_retrying() {
    let mut fixture = Fixture::new();
    provision_root(&fixture, "rooty");
    let bind = reserve_addr();
    let addr = bind.local_addr().unwrap().to_string();
    configure_mesh(
        &fixture,
        &format!("[mesh]\nlisten = '{addr}'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    fixture.start();
    wait_peer_state(&fixture, "self");
}

#[test]
fn extra_tcp_does_not_drop_an_admitted_link() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    leaf.start();
    wait_peer_state(&leaf, "connected");
    let mut raw = TcpStream::connect(&addr).unwrap();
    raw.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
    let _ = raw.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\nnot-a-member-noise");
    wait_peer_state(&leaf, "connected");
}

#[test]
fn pre_admission_cap_drops_extra_tcp_and_still_admits_a_member() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let mut held = Vec::new();
    for _ in 0..PRE_ADMISSION_LIMIT {
        let stream = TcpStream::connect(&addr).unwrap();
        stream.set_nonblocking(true).unwrap();
        held.push(stream);
    }
    thread::sleep(Duration::from_millis(50));
    let mut extra = TcpStream::connect(&addr).unwrap();
    extra
        .set_read_timeout(Some(Duration::from_millis(400)))
        .unwrap();
    let mut buf = [0u8; 8];
    match extra.read(&mut buf) {
        Ok(0) => {}
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe
            ) => {}
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) =>
        {
            panic!("ninth pre-admission connection stayed open: {error}");
        }
        other => panic!("ninth pre-admission connection: {other:?}"),
    }
    drop(held);
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    leaf.start();
    wait_peer_state(&leaf, "connected");
}

#[test]
fn a_foreign_mesh_leaves_no_link() {
    let mut a = Fixture::new();
    let mut b = Fixture::new();
    provision_root(&a, "alpha");
    provision_root(&b, "omega");
    configure_mesh(&a, "[mesh]\nlisten = '127.0.0.1:0'\n");
    a.start();
    let addr = wait_listening(&a);
    configure_mesh(
        &b,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    b.start();
    wait_peer_state(&b, "backoff");
    let status = daemon_status(&b);
    assert!(
        status["mesh"]["peers"]
            .as_array()
            .unwrap()
            .iter()
            .all(|peer| peer["state"] != "connected-outbound"
                && peer["state"] != "connected-inbound"),
        "foreign mesh created a link: {status}"
    );
}

#[test]
fn simultaneous_dial_ends_with_one_link_each() {
    let mut a = Fixture::new();
    let mut b = Fixture::new();
    provision_root(&a, "alpha");
    join_from(&a, &b, "beta");
    redeem_member(&a, &b); // This test arbitrates established members, not competing invite redemptions.
    let bind_a = reserve_addr();
    let bind_b = reserve_addr();
    let addr_a = bind_a.local_addr().unwrap().to_string();
    let addr_b = bind_b.local_addr().unwrap().to_string();
    configure_mesh(
        &a,
        &format!(
            "[mesh]\nlisten = '{addr_a}'\n[[mesh.peers]]\naddress = '{addr_b}'\nkey = '{}'\n",
            fingerprint(ready_mesh(&b).device.spki())
        ),
    );
    configure_mesh(
        &b,
        &format!("[mesh]\nlisten = '{addr_b}'\n[[mesh.peers]]\naddress = '{addr_a}'\n"),
    );
    let gate = a.root.join("admit.gate");
    let gate_s = gate.to_string_lossy().into_owned();
    a.start_with(&[], &[("PI_FAMULUS_MESH_ADMIT_GATE", &gate_s)]);
    b.start_with(&[], &[("PI_FAMULUS_MESH_ADMIT_GATE", &gate_s)]);
    let deadline = a.deadline(TIMEOUT);
    loop {
        let ha = daemon_status(&a)["mesh"]["handshakes"]
            .as_u64()
            .unwrap_or(0);
        let hb = daemon_status(&b)["mesh"]["handshakes"]
            .as_u64()
            .unwrap_or(0);
        if ha >= 2 && hb >= 2 {
            break;
        }
        assert!(deadline.alive(), "both directions never started");
        a.tick_within(&deadline);
        b.tick_within(&deadline);
    }
    thread::sleep(Duration::from_secs(1));
    fs::write(&gate, b"go").unwrap();
    wait_peer_state(&a, "connected");
    wait_peer_state(&b, "connected");
    wait_arbitration_settled(&a, &b);
    let a_smaller = ready_mesh(&a).device.spki() < ready_mesh(&b).device.spki();
    let expected = [
        (
            &a,
            if a_smaller {
                "connected-outbound"
            } else {
                "connected-inbound"
            },
        ),
        (
            &b,
            if a_smaller {
                "connected-inbound"
            } else {
                "connected-outbound"
            },
        ),
    ];
    for (fixture, want) in expected {
        let status = daemon_status(fixture);
        assert_eq!(status["mesh"]["liveSockets"], 1, "{status}");
        let peers = status["mesh"]["peers"].as_array().unwrap();
        let connected = peers
            .iter()
            .filter(|peer| {
                peer["state"]
                    .as_str()
                    .is_some_and(|state| state.starts_with("connected"))
            })
            .count();
        assert_eq!(connected, 1, "{status}");
        let row = peers
            .iter()
            .find(|peer| peer["configured"] == true)
            .unwrap();
        assert!(!row["address"].as_str().unwrap().is_empty(), "{row}");
        assert_eq!(status["mesh"]["liveGenerations"], 1, "{status}");
        assert_eq!(status["mesh"]["meshLinks"], 1, "{status}");
        let pid = status["pid"].as_u64().unwrap();
        assert_eq!(
            established_tcp_for_pid(pid),
            1,
            "pid {pid} tcp={}",
            established_tcp_for_pid(pid)
        );
        let fps: std::collections::HashSet<_> = peers
            .iter()
            .filter(|peer| {
                peer["state"]
                    .as_str()
                    .is_some_and(|state| state.starts_with("connected"))
            })
            .map(|peer| peer["fingerprint"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(fps.len(), 1, "{peers:?}");
        assert_eq!(row["state"], want, "{status}");
    }
    let mut sender = a.plugin("alpha-session", "idle");
    let mut receiver = b.plugin("beta-session", "idle");
    wait_listed_on(&a, "pi/beta-session", &[&b]);
    wait_listed_on(&b, "pi/alpha-session", &[&a]);
    let sent = sender.ok(json!({"op":"send","to":"pi/beta-session","body":"one winner"}));
    assert_eq!(sent["status"], "accepted", "{sent}");
    let frame = receiver.event_stepping(&b, "deliver", 5_000);
    assert!(frame["message_id"].as_str().unwrap().starts_with("remote-"));
    assert_eq!(frame["body"], "one winner");
    receiver.no_event();
    let before = daemon_status(&a)["mesh"]["handshakes"].as_u64().unwrap();
    a.let_pass(60_000);
    let after = daemon_status(&a)["mesh"]["handshakes"].as_u64().unwrap();
    assert!(
        after.saturating_sub(before) <= 3,
        "dialer hot loop: {before} -> {after}"
    );
}

fn established_tcp_for_pid(pid: u64) -> usize {
    let output = common::command("lsof")
        .args([
            "-nP",
            "-a",
            "-p",
            &pid.to_string(),
            "-iTCP",
            "-sTCP:ESTABLISHED",
        ])
        .output();
    let Ok(output) = output else {
        return 0;
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.contains("ESTABLISHED"))
        .count()
}

fn wait_arbitration_settled(a: &Fixture, b: &Fixture) {
    let deadline = a.deadline(TIMEOUT);
    loop {
        let sa = daemon_status(a);
        let sb = daemon_status(b);
        let ta = established_tcp_for_pid(sa["pid"].as_u64().unwrap());
        let tb = established_tcp_for_pid(sb["pid"].as_u64().unwrap());
        if sa["mesh"]["liveSockets"] == 1
            && sb["mesh"]["liveSockets"] == 1
            && sa["mesh"]["meshLinks"] == 1
            && sb["mesh"]["meshLinks"] == 1
            && sa["mesh"]["liveGenerations"] == 1
            && sb["mesh"]["liveGenerations"] == 1
            && ta == 1
            && tb == 1
        {
            return;
        }
        assert!(
            deadline.alive(),
            "arbitration never settled: a={sa} tcp_a={ta} b={sb} tcp_b={tb}"
        );
        a.tick_within(&deadline);
        b.tick_within(&deadline);
    }
}

fn wait_peer_state_wall(fixture: &Fixture, needle: &str) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let status = daemon_status(fixture);
        let peers = status["mesh"]["peers"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if (needle == "disconnected"
            && status["mesh"]["liveSockets"] == 0
            && peers.iter().all(|peer| {
                !peer["state"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("connected"))
            }))
            || peers.iter().any(|peer| {
                peer["state"]
                    .as_str()
                    .is_some_and(|state| state.starts_with(needle))
            })
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "mesh peer never {needle} (wall): {status} log={}",
            fixture.log()
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// Waits, without stepping the clock, until the daemon has a timer `label`
/// with exactly `due_in_ms` of daemon time left. A task arms its timers anew
/// each time it wakes, so the timer shows once the task has caught up with
/// the last step.
pub(crate) fn wait_timer(fixture: &Fixture, label: &str, due_in_ms: u64) {
    let deadline = Instant::now() + RESPONSE_TIMEOUT;
    loop {
        let state = common::clock_request(
            &fixture.root.join("manager"),
            json!({"type":"clock_status"}),
        );
        let armed = state["pending"].as_array().is_some_and(|pending| {
            pending
                .iter()
                .any(|timer| timer["label"] == label && timer["due_in_ms"] == due_in_ms)
        });
        if armed {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "no {label} timer due in {due_in_ms}ms: {state}"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn ready_mesh(fixture: &Fixture) -> pi_famulus::intercom::mesh::identity::LoadedMesh {
    let MeshIdentity::Ready(loaded) = load_mesh(&fixture.root.join("state/mesh")) else {
        panic!("expected ready mesh");
    };
    *loaded
}

fn test_b64(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut i = 0;
    while i < data.len() {
        let a = data[i] as u32;
        let b = if i + 1 < data.len() {
            data[i + 1] as u32
        } else {
            0
        };
        let c = if i + 2 < data.len() {
            data[i + 2] as u32
        } else {
            0
        };
        let n = (a << 16) | (b << 8) | c;
        out.push(T[(n >> 18) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if i + 1 < data.len() {
            T[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if i + 2 < data.len() {
            T[(n & 63) as usize] as char
        } else {
            '='
        });
        i += 3;
    }
    out
}

pub(crate) fn local_identity(fixture: &Fixture) -> std::sync::Arc<LocalIdentity> {
    LocalIdentity::from_loaded(ready_mesh(fixture))
}

fn no_connected_link(fixture: &Fixture) -> bool {
    daemon_status(fixture)["mesh"]["peers"]
        .as_array()
        .map(|peers| {
            peers.iter().all(|peer| {
                !peer["state"]
                    .as_str()
                    .is_some_and(|state| state.starts_with("connected"))
            })
        })
        .unwrap_or(true)
}

fn wait_peer_state_for(fixture: &Fixture, needle: &str, budget: Duration) {
    let deadline = fixture.deadline(budget);
    loop {
        let status = daemon_status(fixture);
        let peers = status["mesh"]["peers"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if (needle == "disconnected"
            && status["mesh"]["liveSockets"] == 0
            && peers.iter().all(|peer| {
                !peer["state"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("connected"))
            }))
            || peers.iter().any(|peer| {
                peer["state"]
                    .as_str()
                    .is_some_and(|state| state.starts_with(needle))
            })
        {
            return;
        }
        assert!(
            deadline.alive(),
            "mesh peer never {needle}: {status} log={}",
            fixture.log()
        );
        fixture.tick_within(&deadline);
    }
}

async fn advertise_pi(
    established: &mut pi_famulus::intercom::mesh::handshake::Established,
    id: &str,
) {
    established
        .send_text(
            &json!({
                "type":"snapshot","sessions":[{"id":id,"name":id,"harness":"pi"}],
            })
            .to_string(),
        )
        .await
        .unwrap();
}

pub(crate) fn mesh_rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

pub(crate) fn dial_on(
    rt: &tokio::runtime::Runtime,
    local: std::sync::Arc<LocalIdentity>,
    addr: &str,
    now_ms: u64,
) -> Result<
    pi_famulus::intercom::mesh::handshake::Established,
    pi_famulus::intercom::mesh::handshake::HandshakeError,
> {
    rt.block_on(async {
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let _ = tcp.set_nodelay(true);
        dial(tcp, local, None, now_ms).await
    })
}

fn dial_addr(
    local: std::sync::Arc<LocalIdentity>,
    addr: &str,
    now_ms: u64,
) -> Result<
    pi_famulus::intercom::mesh::handshake::Established,
    pi_famulus::intercom::mesh::handshake::HandshakeError,
> {
    dial_on(&mesh_rt(), local, addr, now_ms)
}

#[test]
fn refusal_no_credential_leaves_no_link() {
    let mut root = Fixture::new();
    let stranger = Fixture::new();
    provision_root(&root, "rooty");
    provision_root(&stranger, "stranger");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let local = local_identity(&stranger).with_replaced_presentation(Vec::new());
    assert!(dial_addr(local, &addr, 0).is_err());
    assert!(no_connected_link(&root), "{}", daemon_status(&root));
}

#[test]
fn refusal_expired_credential_leaves_no_link() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    fs::create_dir_all(leaf.root.join("state")).unwrap();
    let token = invite(&mesh_home(&root), Some("1ms"), false, 0)
        .unwrap()
        .stdout;
    join(&mesh_home(&leaf), &token, Some("leaf"), 0).unwrap();
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    root.let_pass(5 * 60 * 1000 + 2_000);
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    leaf.start();
    wait_peer_state_for(&leaf, "backoff", Duration::from_secs(15));
    assert!(no_connected_link(&root), "{}", daemon_status(&root));
    assert!(no_connected_link(&leaf), "{}", daemon_status(&leaf));
}

#[test]
fn refusal_not_yet_valid_credential_leaves_no_link() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root_at(&root, "rooty", 1_000_000);
    join_from_at(&root, &leaf, "leaf", 1_000_000);
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    leaf.start();
    wait_peer_state(&leaf, "backoff");
    assert!(no_connected_link(&root), "{}", daemon_status(&root));
}

#[test]
fn refusal_credential_spki_mismatch_leaves_no_link() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    let other = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    join_from(&root, &other, "other");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let presentation = ready_mesh(&other).presentation.as_bytes().to_vec();
    let local = local_identity(&leaf).with_replaced_presentation(presentation);
    assert!(dial_addr(local, &addr, 0).is_err());
    assert!(no_connected_link(&root), "{}", daemon_status(&root));
}

#[test]
fn refusal_revoked_at_the_root_leaves_no_link() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    let fp = fingerprint(ready_mesh(&leaf).device.spki());
    revoke(&mesh_home(&root), Some(&fp), None).unwrap();
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    leaf.start();
    wait_peer_state(&leaf, "backoff");
    let root_status = daemon_status(&root);
    assert!(no_connected_link(&root), "{root_status}");
    assert_eq!(
        root_status["mesh"]["liveSockets"], 0,
        "revoked dial retained a live socket: {root_status}"
    );
}

fn provision_root_at(fixture: &Fixture, name: &str, now: u64) {
    fs::create_dir_all(fixture.root.join("state")).unwrap();
    create(&mesh_home(fixture), Some(name), now).unwrap();
}

fn join_from_at(root: &Fixture, member: &Fixture, name: &str, now: u64) {
    fs::create_dir_all(member.root.join("state")).unwrap();
    let token = invite(&mesh_home(root), Some("1h"), false, now)
        .unwrap()
        .stdout;
    join(&mesh_home(member), &token, Some(name), now).unwrap();
}

#[test]
fn same_direction_redial_after_peer_restart_replaces_the_dead_link() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    leaf.start();
    wait_peer_state(&leaf, "connected");
    wait_peer_state(&root, "connected");
    leaf.stop();
    wait_peer_state_for(&root, "disconnected", Duration::from_secs(15));
    leaf.start();
    wait_peer_state(&leaf, "connected");
    wait_peer_state(&root, "connected");
    let connected = daemon_status(&root)["mesh"]["peers"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|peer| {
            peer["state"]
                .as_str()
                .is_some_and(|state| state.starts_with("connected"))
        })
        .count();
    assert_eq!(connected, 1, "{}", daemon_status(&root));
}

type RawPeer = pi_famulus::intercom::mesh::handshake::Established;

/// A root daemon linked to one member device, played by the test. The device
/// has published `pi/dest`; `first` is the connection the root uses.
fn linked_raw_member() -> (Fixture, Fixture, tokio::runtime::Runtime, RawPeer, String) {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let rt = mesh_rt();
    let mut first = dial_on(&rt, local_identity(&leaf), &addr, 0).unwrap();
    wait_peer_state(&root, "connected");
    rt.block_on(first.send_text(RAW_MEMBER_SESSIONS)).unwrap();
    wait_listed(&root, "pi/dest");
    (root, leaf, rt, first, addr)
}

const RAW_MEMBER_SESSIONS: &str = r#"{"type":"snapshot","sessions":[{"id":"pi/dest","name":"dest","harness":"pi","status":"busy","notify_idle":true},{"id":"pi/leaf-session","name":"leaf-session","harness":"pi"}]}"#;

/// Answer the root's dial as `leaf`.
fn accept_dial(
    rt: &tokio::runtime::Runtime,
    listener: &tokio::net::TcpListener,
    leaf: &Fixture,
) -> RawPeer {
    rt.block_on(async {
        let (tcp, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
            .await
            .expect("the root never dialled its peer")
            .unwrap();
        let _ = tcp.set_nodelay(true);
        accept(tcp, local_identity(leaf), 0).await.unwrap()
    })
}

/// Answer as `leaf` the dial the root makes once it has waited out the end
/// of its last link to that device. The listener has a port the system
/// chose, which the daemon of another test may still be dialling from the
/// time it was another listener's: a connection that does not get through
/// the handshake is not the root's, and is left.
fn accept_next_dial(
    rt: &tokio::runtime::Runtime,
    listener: &tokio::net::TcpListener,
    leaf: &Fixture,
    root: &Fixture,
) -> RawPeer {
    let deadline = root.deadline(TIMEOUT);
    loop {
        let dialled = rt.block_on(async {
            tokio::time::timeout(Duration::from_millis(50), listener.accept()).await
        });
        if let Ok(accepted) = dialled {
            let (tcp, _) = accepted.unwrap();
            let _ = tcp.set_nodelay(true);
            if let Ok(link) = rt.block_on(accept(tcp, local_identity(leaf), 0)) {
                return link;
            }
        }
        assert!(deadline.alive(), "the root never dialled its peer again");
        root.tick_within(&deadline);
    }
}

/// Dial the root again as the same device. The root replaces the connection
/// it was using, and starts its session on the new one with a snapshot.
fn redial(rt: &tokio::runtime::Runtime, leaf: &Fixture, addr: &str) -> RawPeer {
    let mut next = dial_on(rt, local_identity(leaf), addr, 0).unwrap();
    rt.block_on(read_frame(&mut next, |frame| frame["type"] == "snapshot"));
    next
}

/// Read what has arrived, which answers the pings in it: a peer that the test
/// only holds is taken for dead after 30s of the daemon's clock.
fn answer_pings(rt: &tokio::runtime::Runtime, peer: &mut RawPeer) {
    rt.block_on(async {
        while let Ok(Ok(_)) =
            tokio::time::timeout(Duration::from_millis(10), peer.read_text()).await
        {}
    });
}

async fn read_frame(peer: &mut RawPeer, wanted: impl Fn(&Value) -> bool) -> Value {
    let read = async {
        loop {
            let text = peer
                .read_text()
                .await
                .expect("the daemon closed the connection");
            let frame: Value = serde_json::from_str(&text).unwrap();
            if wanted(&frame) {
                return frame;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), read)
        .await
        .expect("the daemon never wrote the expected frame")
}

async fn read_reply(peer: &mut RawPeer, id: &str) -> Value {
    read_frame(peer, |frame| {
        frame["rpc_reply"] == true && frame["id"] == id
    })
    .await
}

/// Send `frame` on a link and return once the daemon has dealt with it: it
/// answers a request that follows the frame on the link only after that.
fn send_and_wait(rt: &tokio::runtime::Runtime, peer: &mut RawPeer, frame: &Value) {
    let id = uuid::Uuid::new_v4().to_string();
    let request = json!({"type":"idle_cancel","id":id,"subscription_id":id});
    rt.block_on(async {
        peer.send_text(&frame.to_string()).await.unwrap();
        peer.send_text(&request.to_string()).await.unwrap();
        read_reply(peer, &id).await
    });
}

/// The daemon has neither closed this connection nor has anything more to
/// say on it.
fn open_and_quiet(rt: &tokio::runtime::Runtime, peer: &mut RawPeer) -> bool {
    rt.block_on(async {
        loop {
            match tokio::time::timeout(Duration::from_millis(300), peer.read_text()).await {
                Err(_) => return true,
                Ok(Err(_)) => return false,
                Ok(Ok(_)) => {}
            }
        }
    })
}

fn closed(rt: &tokio::runtime::Runtime, peer: &mut RawPeer) -> bool {
    rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while peer.read_text().await.is_ok() {}
        })
        .await
        .is_ok()
    })
}

fn wait_established_tcp(fixture: &Fixture, want: usize) {
    let pid = daemon_status(fixture)["pid"].as_u64().unwrap();
    let deadline = Instant::now() + TIMEOUT;
    while established_tcp_for_pid(pid) != want {
        assert!(
            Instant::now() < deadline,
            "the daemon holds {} established TCP connections, expected {want}",
            established_tcp_for_pid(pid)
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn device_send(rpc: &str, mid: &str) -> String {
    format!(
        r#"{{"type":"send","id":"{rpc}","message_id":"{mid}","to":"pi/target","body":"once","reply_to":"pi/leaf-session","created_at_ms":0,"expires_at_ms":100000}}"#
    )
}

#[test]
fn replaced_connection_delivers_a_send_written_to_it_exactly_once() {
    let (root, leaf, rt, mut first, addr) = linked_raw_member();
    let mut target = root.plugin("target", "idle");
    let mut second = redial(&rt, &leaf, &addr);
    let mid = uuid::Uuid::new_v4().to_string();
    // The device wrote this before it learned that its redial had won.
    let ack = rt.block_on(async {
        first
            .send_text(&device_send("on-first", &mid))
            .await
            .unwrap();
        read_reply(&mut first, "on-first").await
    });
    assert_eq!(ack["status"], "accepted", "{ack}");
    let deliver = target.event_stepping(&root, "deliver", 5_000);
    assert_eq!(deliver["body"], "once", "{deliver}");
    // The same message sent again on the connection in use is not a second delivery.
    let ack = rt.block_on(async {
        second
            .send_text(&device_send("on-second", &mid))
            .await
            .unwrap();
        read_reply(&mut second, "on-second").await
    });
    assert_eq!(ack["status"], "accepted", "{ack}");
    root.let_pass(1_000);
    target.no_event();
}

#[test]
fn replaced_connection_delivers_an_idle_notice_written_to_it() {
    let (root, leaf, rt, mut first, addr) = linked_raw_member();
    let watcher = root.plugin("watcher", "busy");
    let subscribing = std::thread::spawn(move || {
        let mut watcher = watcher;
        let reply = watcher.ok(json!({"op":"subscribe_idle","to":"pi/dest"}));
        (reply, watcher)
    });
    let subscribe = rt.block_on(read_frame(&mut first, |frame| {
        frame["type"] == "idle_subscribe"
    }));
    let sub_id = subscribe["subscription_id"].as_str().unwrap().to_string();
    rt.block_on(
        first.send_text(
            &json!({"type":"idle_subscribe","id":subscribe["id"],"rpc_reply":true,
            "subscription_id":sub_id,"status":"subscribed"})
            .to_string(),
        ),
    )
    .unwrap();
    let (subscribed, mut watcher) = subscribing.join().unwrap();
    assert_eq!(subscribed["status"], "subscribed", "{subscribed}");
    let _second = redial(&rt, &leaf, &addr);
    rt.block_on(
        first.send_text(
            &json!({"type":"idle_notice","subscription_id":sub_id,"watcher":"pi/watcher",
            "from":"pi/dest","status":"idle"})
            .to_string(),
        ),
    )
    .unwrap();
    let notice = watcher.event_stepping(&root, "idle_notice", 2_000);
    assert_eq!(notice["subscription_id"], sub_id, "{notice}");
    assert_eq!(notice["status"], "idle", "{notice}");
}

#[test]
fn replaced_connection_that_is_still_receiving_is_read_past_the_grace_period() {
    let (root, leaf, rt, mut first, addr) = linked_raw_member();
    let _second = redial(&rt, &leaf, &addr);
    // Stands for a large frame the peer is still sending: bytes keep arriving.
    let frame = json!({"type":"idle_cancel","subscription_id":"unknown"}).to_string();
    for _ in 0..3 {
        rt.block_on(first.send_text(&frame)).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        root.let_pass(DRAIN_GRACE_MS - 1_000);
    }
    assert!(
        open_and_quiet(&rt, &mut first),
        "a replaced connection was closed while bytes were still arriving on it"
    );
    for _ in 0..2 {
        root.let_pass(DRAIN_GRACE_MS);
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(
        closed(&rt, &mut first),
        "a silent replaced connection outlived its grace period"
    );
}

#[test]
fn a_replaced_connection_is_not_read_for_ever() {
    let (root, leaf, rt, mut first, addr) = linked_raw_member();
    let mut second = redial(&rt, &leaf, &addr);
    let frame = json!({"type":"idle_cancel","subscription_id":"unknown"}).to_string();
    // Bytes keep arriving past the longest a large frame may take, 37s.
    for _ in 0..12 {
        let _ = rt.block_on(first.send_text(&frame));
        std::thread::sleep(Duration::from_millis(150));
        answer_pings(&rt, &mut second);
        root.let_pass(DRAIN_GRACE_MS - 1_000);
    }
    assert!(closed(&rt, &mut first), "a replaced connection outlived the cap");
}

#[test]
fn send_written_to_a_replaced_connection_is_acknowledged_and_not_repeated() {
    let (root, leaf, rt, mut first, addr) = linked_raw_member();
    let mut sender = root.plugin("root-session", "idle");
    let sending =
        std::thread::spawn(move || sender.call(json!({"op":"send","to":"pi/dest","body":"once"})));
    let request = rt.block_on(read_frame(&mut first, |frame| frame["type"] == "send"));
    let mut second = redial(&rt, &leaf, &addr);
    rt.block_on(
        first.send_text(
            &json!({"type":"send","id":request["id"],"rpc_reply":true,
            "message_id":request["message_id"],"status":"accepted"})
            .to_string(),
        ),
    )
    .unwrap();
    let sent = sending.join().unwrap();
    assert_eq!(sent["status"], "accepted", "{sent}");
    assert_eq!(sent["message_id"], request["message_id"], "{sent}");
    rt.block_on(assert_no_mesh_send(&mut second));
}

#[test]
fn send_after_the_link_is_replaced_finds_the_session_and_uses_the_new_connection() {
    let (root, leaf, rt, _first, addr) = linked_raw_member();
    let mut sender = root.plugin("root-session", "idle");
    // The device has not published its sessions on the new connection yet.
    let mut second = redial(&rt, &leaf, &addr);
    assert!(
        root.sessions().iter().any(|row| row["id"] == "pi/dest"),
        "the peer's sessions disappeared when its link was replaced: {:?}",
        root.sessions()
    );
    let sending = std::thread::spawn(move || {
        sender.call(json!({"op":"send","to":"pi/dest","body":"during"}))
    });
    let request = rt.block_on(read_frame(&mut second, |frame| frame["type"] == "send"));
    assert_eq!(request["body"], "during", "{request}");
    rt.block_on(
        second.send_text(
            &json!({"type":"send","id":request["id"],"rpc_reply":true,
            "message_id":request["message_id"],"status":"accepted"})
            .to_string(),
        ),
    )
    .unwrap();
    let sent = sending.join().unwrap();
    assert_eq!(sent["status"], "accepted", "{sent}");
}

#[test]
fn replaced_connection_is_closed_when_its_grace_period_ends() {
    let (root, leaf, rt, mut first, addr) = linked_raw_member();
    let _second = redial(&rt, &leaf, &addr);
    root.let_pass(DRAIN_GRACE_MS - 500);
    assert!(
        open_and_quiet(&rt, &mut first),
        "the replaced connection was closed, or written to, before its grace period ended"
    );
    wait_established_tcp(&root, 2);
    root.let_pass(1_000);
    assert!(
        closed(&rt, &mut first),
        "a silent replaced connection outlived its grace period"
    );
    wait_established_tcp(&root, 1);
    let mesh = daemon_status(&root)["mesh"].clone();
    assert_eq!(mesh["liveSockets"], 1, "{mesh}");
    assert_eq!(mesh["liveGenerations"], 1, "{mesh}");
    assert_eq!(mesh["meshLinks"], 1, "{mesh}");
}

#[test]
fn only_the_latest_replaced_connection_is_kept_open() {
    let (root, leaf, rt, mut first, addr) = linked_raw_member();
    let mut second = redial(&rt, &leaf, &addr);
    let _third = redial(&rt, &leaf, &addr);
    assert!(
        closed(&rt, &mut first),
        "two replaced connections of one device stayed open"
    );
    assert!(
        open_and_quiet(&rt, &mut second),
        "the latest replaced connection was not kept"
    );
    wait_established_tcp(&root, 2);
}

#[test]
fn receipts_for_a_send_read_on_a_replaced_connection_use_the_connection_in_use() {
    let (root, leaf, rt, mut first, addr) = linked_raw_member();
    let mut target = root.plugin("target", "idle");
    let mut second = redial(&rt, &leaf, &addr);
    let mid = uuid::Uuid::new_v4().to_string();
    let ack = rt.block_on(async {
        first
            .send_text(&device_send("on-first", &mid))
            .await
            .unwrap();
        read_reply(&mut first, "on-first").await
    });
    assert_eq!(ack["status"], "accepted", "{ack}");
    let deliver = target.event_stepping(&root, "deliver", 5_000);
    let receipt = |frame: &Value| frame["type"] == "receipt" && frame["message_id"] == mid.as_str();
    let delivered = rt.block_on(read_frame(&mut second, receipt));
    assert_eq!(delivered["status"], "delivered", "{delivered}");
    assert_eq!(delivered["from"], "pi/target", "{delivered}");
    target.ok(json!({"op":"receipt","message_id":deliver["message_id"],"status":"read"}));
    let read = rt.block_on(read_frame(&mut second, receipt));
    assert_eq!(read["status"], "read", "{read}");
    assert!(
        open_and_quiet(&rt, &mut first),
        "the replaced connection was closed, or a receipt was written to it"
    );
}

fn assert_no_link(root: &Fixture) {
    wait_peer_state(root, "disconnected");
    root.wait_absent("pi/dest");
    wait_established_tcp(root, 0);
    let mesh = daemon_status(root)["mesh"].clone();
    assert_eq!(mesh["liveSockets"], 0, "{mesh}");
    assert_eq!(mesh["liveGenerations"], 0, "{mesh}");
    assert_eq!(mesh["meshLinks"], 0, "{mesh}");
}

#[test]
fn link_ending_while_a_replaced_connection_is_read_ends_both() {
    let ReplacedDial {
        root,
        leaf: _leaf,
        rt,
        listener,
        mut first,
        second,
        addr: _addr,
        request,
        sending,
    } = replaced_member_dial();
    // The link in use ends, and the root's next dial finds nobody.
    drop(listener);
    drop(second);
    assert!(
        closed(&rt, &mut first),
        "the replaced connection outlived the link"
    );
    let sent = sending.join().unwrap();
    assert_eq!(sent["status"], "unknown", "{sent}");
    assert_eq!(sent["message_id"], request["message_id"], "{sent}");
    assert_no_link(&root);
}

#[test]
fn replaced_connection_ending_first_leaves_the_link_in_use() {
    let (root, leaf, rt, mut first, addr) = linked_raw_member();
    let mut target = root.plugin("target", "idle");
    let mut sender = root.plugin("root-session", "idle");
    let sending =
        std::thread::spawn(move || sender.call(json!({"op":"send","to":"pi/dest","body":"open"})));
    rt.block_on(read_frame(&mut first, |frame| frame["type"] == "send"));
    let mut second = redial(&rt, &leaf, &addr);
    drop(first);
    let sent = sending.join().unwrap();
    assert_eq!(sent["status"], "unknown", "{sent}");
    assert_eq!(sent["error"], "unknown: link closed", "{sent}");
    wait_established_tcp(&root, 1);
    assert!(
        root.sessions().iter().any(|row| row["id"] == "pi/dest"),
        "{:?}",
        root.sessions()
    );
    let mesh = daemon_status(&root)["mesh"].clone();
    assert_eq!(mesh["liveSockets"], 1, "{mesh}");
    assert_eq!(mesh["liveGenerations"], 1, "{mesh}");
    assert_eq!(mesh["meshLinks"], 1, "{mesh}");
    let ack = rt.block_on(async {
        second
            .send_text(&device_send("in-use", &uuid::Uuid::new_v4().to_string()))
            .await
            .unwrap();
        read_reply(&mut second, "in-use").await
    });
    assert_eq!(ack["status"], "accepted", "{ack}");
    assert_eq!(
        target.event_stepping(&root, "deliver", 5_000)["body"],
        "once"
    );
    drop(second);
    assert_no_link(&root);
}

#[test]
fn shutdown_closes_a_replaced_connection_that_is_still_read() {
    let (mut root, leaf, rt, mut first, addr) = linked_raw_member();
    let mut second = redial(&rt, &leaf, &addr);
    assert!(
        open_and_quiet(&rt, &mut first),
        "the replaced connection was not kept"
    );
    let pid = root.daemon_pid();
    root.stop();
    assert!(
        closed(&rt, &mut first),
        "shutdown left the replaced connection open"
    );
    assert!(closed(&rt, &mut second), "shutdown left the link open");
    assert!(
        unsafe { libc::kill(pid as i32, 0) } != 0,
        "the daemon is still running"
    );
    assert!(
        root.manager_log().contains("shutdown complete"),
        "the daemon did not finish its own shutdown: {}",
        root.manager_log()
    );
}

#[test]
fn revoking_a_device_closes_its_replaced_connection_without_waiting() {
    let (root, leaf, rt, mut first, addr) = linked_raw_member();
    let mut second = redial(&rt, &leaf, &addr);
    assert!(
        open_and_quiet(&rt, &mut first),
        "the replaced connection was not kept"
    );
    let leaf_id = local_identity(&leaf);
    revoke(
        &mesh_home(&root),
        Some(&fingerprint(leaf_id.device_spki())),
        None,
    )
    .unwrap();
    // The root notices at its next identity check, well inside the grace period.
    root.let_pass(DRAIN_GRACE_MS / 5);
    assert!(
        closed(&rt, &mut first),
        "a revoked device kept its replaced connection"
    );
    assert!(closed(&rt, &mut second), "a revoked device kept its link");
    wait_established_tcp(&root, 0);
    // The root keeps its listener, and refuses the device there.
    assert_eq!(
        wait_listening(&root),
        addr,
        "the root bound its listener again for the revocation"
    );
    assert!(dial_on(&rt, leaf_id, &addr, 0).is_err());
}

#[test]
fn unauthenticated_dial_does_not_replace_the_link_or_stay_open() {
    let (root, leaf, rt, mut first, addr) = linked_raw_member();
    let mut target = root.plugin("target", "idle");
    let unauthenticated = local_identity(&leaf).with_replaced_presentation(Vec::new());
    assert!(dial_on(&rt, unauthenticated, &addr, 0).is_err());
    wait_established_tcp(&root, 1);
    let mesh = daemon_status(&root)["mesh"].clone();
    assert_eq!(mesh["liveSockets"], 1, "{mesh}");
    // The link in use is still the first connection.
    let ack = rt.block_on(async {
        first
            .send_text(&device_send("in-use", &uuid::Uuid::new_v4().to_string()))
            .await
            .unwrap();
        read_reply(&mut first, "in-use").await
    });
    assert_eq!(ack["status"], "accepted", "{ack}");
    assert_eq!(
        target.event_stepping(&root, "deliver", 5_000)["body"],
        "once"
    );
}

/// A member whose device key sorts after the root's (`root_first`) or before
/// it. Of two crossing dials, the one from the smaller key is kept.
///
/// The root, whose daemon must not have started, is given a new identity
/// with every draw as well. Against one root the chance that a member's key
/// falls on the wanted side is the place of the root's key among all keys,
/// not one half: one root in a hundred needs more than a hundred members.
/// With both keys new, a draw is a coin flip.
fn member_ordered(root: &Fixture, root_first: bool) -> Fixture {
    const DRAWS: usize = 64;
    assert!(
        root.child.is_none(),
        "the root's daemon has loaded its identity"
    );
    let name = ready_mesh(root).name;
    for _ in 0..DRAWS {
        let leaf = Fixture::new();
        join_from(root, &leaf, "leaf");
        redeem_member(root, &leaf);
        if (ready_mesh(root).device.spki() < ready_mesh(&leaf).device.spki()) == root_first {
            return leaf;
        }
        fs::remove_dir_all(root.root.join("state")).unwrap();
        provision_root(root, &name);
    }
    panic!(
        "{DRAWS} pairs of new device keys all sorted the same way (root first: {})",
        !root_first
    );
}

/// The root and a member dial each other. Whichever connection the tie-break
/// drops, a send the member had already written to it is delivered once and
/// acknowledged on it.
fn crossing_dial_delivers_what_the_dropped_connection_carried(root_keeps_its_dial: bool) {
    let mut root = Fixture::new();
    provision_root(&root, "rooty");
    let leaf = member_ordered(&root, root_keeps_its_dial);
    let rt = mesh_rt();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let leaf_addr = listener.local_addr().unwrap();
    configure_mesh(
        &root,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{leaf_addr}'\n"),
    );
    root.start();
    let addr = wait_listening(&root);
    let mut target = root.plugin("target", "idle");
    let mut sender = root.plugin("root-session", "idle");
    // The root's dial is admitted first.
    let mut accepted = accept_dial(&rt, &listener, &leaf);
    rt.block_on(read_frame(&mut accepted, |frame| {
        frame["type"] == "snapshot"
    }));
    if !root_keeps_its_dial {
        rt.block_on(advertise_pi(&mut accepted, "pi/leaf-session"));
        wait_listed(&root, "pi/leaf-session");
    }
    // The member's dial crosses it.
    let mut dialled = dial_on(&rt, local_identity(&leaf), &addr, 0).unwrap();
    let (dropped, kept, kept_state) = if root_keeps_its_dial {
        // The root refuses the member's dial when it admits it. The member
        // had admitted its own dial first, and published its sessions on it.
        rt.block_on(advertise_pi(&mut dialled, "pi/leaf-session"));
        (&mut dialled, &mut accepted, "connected-outbound")
    } else {
        // The root moves to the member's dial and leaves its own.
        rt.block_on(read_frame(&mut dialled, |frame| {
            frame["type"] == "snapshot"
        }));
        (&mut accepted, &mut dialled, "connected-inbound")
    };
    let mid = uuid::Uuid::new_v4().to_string();
    let ack = rt.block_on(async {
        dropped
            .send_text(&device_send("crossed", &mid))
            .await
            .unwrap();
        read_reply(dropped, "crossed").await
    });
    assert_eq!(ack["status"], "accepted", "{ack}");
    let deliver = target.event_stepping(&root, "deliver", 5_000);
    assert_eq!(deliver["body"], "once", "{deliver}");
    root.let_pass(1_000);
    target.no_event();
    let mesh = daemon_status(&root)["mesh"].clone();
    assert_eq!(mesh["liveSockets"], 1, "{mesh}");
    assert_eq!(mesh["liveGenerations"], 1, "{mesh}");
    // The tie-break's choice stands: the root goes on sending on the
    // connection it kept, not on the one it has only read.
    assert_eq!(configured_peer_state(&root), kept_state, "{mesh}");
    let sending = std::thread::spawn(move || {
        sender.call(json!({"op":"send","to":"pi/leaf-session","body":"kept"}))
    });
    let request = rt.block_on(read_frame(kept, |frame| frame["type"] == "send"));
    assert_eq!(request["body"], "kept", "{request}");
    rt.block_on(
        kept.send_text(
            &json!({"type":"send","id":request["id"],"rpc_reply":true,
            "message_id":request["message_id"],"status":"accepted"})
            .to_string(),
        ),
    )
    .unwrap();
    let sent = sending.join().unwrap();
    assert_eq!(sent["status"], "accepted", "{sent}");
}

#[test]
fn dial_refused_by_the_tie_break_is_read_and_does_not_replace_the_link() {
    crossing_dial_delivers_what_the_dropped_connection_carried(true);
}

/// A root that has a member's address configured and dials it, with the
/// member played by the test. The member's own dial was admitted first, and
/// the root wrote a send to it. Then the member answered the root's dial,
/// which replaced the member's: `first` is still read and its send is
/// unanswered, `second` is in use. The root's key sorts first, so the
/// tie-break refuses a further dial from the member.
struct ReplacedDial {
    root: Fixture,
    leaf: Fixture,
    rt: tokio::runtime::Runtime,
    listener: tokio::net::TcpListener,
    first: RawPeer,
    second: RawPeer,
    addr: String,
    request: Value,
    sending: std::thread::JoinHandle<Value>,
}

fn replaced_member_dial() -> ReplacedDial {
    let mut root = Fixture::new();
    provision_root(&root, "rooty");
    let leaf = member_ordered(&root, true);
    let rt = mesh_rt();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let leaf_addr = listener.local_addr().unwrap();
    configure_mesh(
        &root,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{leaf_addr}'\n"),
    );
    root.start();
    let addr = wait_listening(&root);
    let mut sender = root.plugin("root-session", "idle");
    // The member's dial is admitted while the root's own dial waits for an
    // answer, and the root writes a send to it.
    let mut first = dial_on(&rt, local_identity(&leaf), &addr, 0).unwrap();
    rt.block_on(first.send_text(RAW_MEMBER_SESSIONS)).unwrap();
    wait_listed(&root, "pi/dest");
    let sending =
        std::thread::spawn(move || sender.call(json!({"op":"send","to":"pi/dest","body":"open"})));
    let request = rt.block_on(read_frame(&mut first, |frame| frame["type"] == "send"));
    // The member answers the root's dial, which replaces the member's.
    let mut second = accept_dial(&rt, &listener, &leaf);
    rt.block_on(read_frame(&mut second, |frame| frame["type"] == "snapshot"));
    assert!(
        open_and_quiet(&rt, &mut first),
        "the replaced connection was not kept"
    );
    ReplacedDial {
        root,
        leaf,
        rt,
        listener,
        first,
        second,
        addr,
        request,
        sending,
    }
}

/// A replaced connection is still read and a request on it awaits its reply
/// when the same device dials again and the tie-break refuses the dial. Only
/// one connection is read besides the one in use: the refused dial takes the
/// place of the replaced one, whose open request is reported as unknown.
#[test]
fn refused_dial_is_read_in_place_of_a_replaced_connection_with_an_open_request() {
    let ReplacedDial {
        root,
        leaf,
        rt,
        listener: _listener,
        mut first,
        mut second,
        addr,
        request,
        sending,
    } = replaced_member_dial();
    let mut target = root.plugin("target", "idle");
    let mut refused = dial_on(&rt, local_identity(&leaf), &addr, 0).unwrap();
    let ack = rt.block_on(async {
        refused
            .send_text(&device_send("refused", &uuid::Uuid::new_v4().to_string()))
            .await
            .unwrap();
        read_reply(&mut refused, "refused").await
    });
    assert_eq!(ack["status"], "accepted", "{ack}");
    assert_eq!(
        target.event_stepping(&root, "deliver", 5_000)["body"],
        "once"
    );
    let sent = sending.join().unwrap();
    assert_eq!(sent["status"], "unknown", "{sent}");
    assert_eq!(sent["message_id"], request["message_id"], "{sent}");
    assert!(
        closed(&rt, &mut first),
        "two connections were read besides the one in use"
    );
    assert!(
        open_and_quiet(&rt, &mut refused),
        "the refused dial was not kept"
    );
    assert!(
        open_and_quiet(&rt, &mut second),
        "the link in use was closed"
    );
    assert_eq!(
        configured_peer_state(&root),
        "connected-outbound",
        "the refused dial replaced the link"
    );
    wait_established_tcp(&root, 2);
}

#[test]
fn connection_dropped_for_a_crossing_dial_is_read_before_it_closes() {
    crossing_dial_delivers_what_the_dropped_connection_carried(false);
}

#[test]
fn ping_timeout_closes_the_link() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let local = local_identity(&leaf);
    let established = dial_addr(local, &addr, 0).unwrap();
    // The link's session works in real time and only this test moves the
    // clock. Before each stretch of steps the test waits, without stepping,
    // until the session has armed the timer the stretch ends at, so the ping
    // goes out and the link closes at a known daemon time.
    wait_peer_state_wall(&root, "connected");
    let _hold = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(90));
        drop(established);
    });
    // The first ping is due one interval after the session started.
    wait_timer(&root, "intercom-mesh-ping", PING_INTERVAL_MS);
    root.let_pass(PING_INTERVAL_MS);
    // It went out when it was due: the peer has the whole wait to answer.
    wait_timer(&root, "intercom-mesh-pong", PONG_WAIT_MS);
    root.let_pass(PONG_WAIT_MS - 250);
    wait_timer(&root, "intercom-mesh-pong", 250);
    let status = daemon_status(&root);
    assert_eq!(
        status["mesh"]["liveSockets"], 1,
        "closed before the pong was overdue: {status}"
    );
    // The peer never answered: the link closes as the wait ends.
    root.let_pass(250);
    wait_peer_state_wall(&root, "disconnected");
}

#[test]
fn short_first_invite_becomes_member_and_keeps_the_link() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    fs::create_dir_all(leaf.root.join("state")).unwrap();
    let token = invite(&mesh_home(&root), Some("1ms"), false, 0)
        .unwrap()
        .stdout;
    join(&mesh_home(&leaf), &token, Some("leaf"), 0).unwrap();
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    leaf.start();
    wait_peer_state(&leaf, "connected");
    wait_member(&leaf);
    root.let_pass(2_000);
    leaf.let_pass(2_000);
    wait_peer_state(&leaf, "connected");
    assert_eq!(daemon_status(&leaf)["mesh"]["liveSockets"], 1);
}

#[test]
fn disabling_messaging_closes_listener_and_links() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    leaf.start();
    wait_peer_state(&leaf, "connected");
    assert_eq!(daemon_status(&leaf)["mesh"]["liveSockets"], 1);

    // No setting turns messaging off; only the harness switch does. Restart
    // on the same address under it and check that the bridge stays down
    // while the manager is up.
    let config_path = root.root.join("client.toml");
    root.stop();
    let config = fs::read_to_string(&config_path)
        .unwrap()
        .replace("listen = '127.0.0.1:0'", &format!("listen = '{addr}'"));
    fs::write(&config_path, config).unwrap();
    root.spawn_serve(&[], &[("PI_FAMULUS_NO_INTERCOM", "1")]);
    let mut manager = manager_status_connection(&root);
    let status = manager.request_ok(json!({"type":"status"}));
    assert_eq!(status["messaging"]["state"], "inactive", "{status}");
    assert_eq!(status["messaging"]["connected_peers"], 0, "{status}");
    let response = manager.request(json!({"type":"intercom","op":{"op":"list"}}));
    assert_eq!(
        response["error"]["code"], "E_INTERCOM_DISABLED",
        "{response}"
    );
    assert!(
        TcpStream::connect(&addr).is_err(),
        "disabled bridge reopened its listener"
    );
    wait_peer_state_for(&leaf, "backoff", Duration::from_secs(15));
    assert_eq!(daemon_status(&leaf)["mesh"]["liveSockets"], 0);
}

#[test]
fn removing_listen_stops_accepting_but_keeps_outbound() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    let bind_root = reserve_addr();
    let bind_leaf = reserve_addr();
    let addr_root = bind_root.local_addr().unwrap().to_string();
    let addr_leaf = bind_leaf.local_addr().unwrap().to_string();
    configure_mesh(
        &root,
        &format!("[mesh]\nlisten = '{addr_root}'\n[[mesh.peers]]\naddress = '{addr_leaf}'\n"),
    );
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '{addr_leaf}'\n[[mesh.peers]]\naddress = '{addr_root}'\n"),
    );
    root.start();
    leaf.start();
    wait_peer_state(&root, "connected");
    wait_peer_state(&leaf, "connected");
    root.stop();
    configure_mesh(
        &root,
        &format!("[mesh]\nlisten = ''\n[[mesh.peers]]\naddress = '{addr_leaf}'\n"),
    );
    root.start();
    wait_peer_state(&root, "connected");
    assert!(TcpStream::connect(&addr_root).is_err());
    assert_eq!(
        daemon_status(&root)["mesh"]["listener"],
        "unbound",
        "{}",
        daemon_status(&root)
    );
}

#[test]
fn bind_failure_retries_with_backoff_visible_in_status() {
    let mut root = Fixture::new();
    provision_root(&root, "rooty");
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = occupied.local_addr().unwrap().to_string();
    configure_mesh(&root, &format!("[mesh]\nlisten = '{addr}'\n"));
    root.start();
    let deadline = root.deadline(TIMEOUT);
    loop {
        let status = daemon_status(&root);
        let listener = status["mesh"]["listener"].as_str().unwrap_or_default();
        if listener.contains("bind failed") {
            assert!(status["mesh"]["listenerRetryAt"].is_number(), "{status}");
            return;
        }
        assert!(
            deadline.alive(),
            "bind failure never reported: {status} log={}",
            root.log()
        );
        root.tick_within(&deadline);
    }
}

#[test]
fn mesh_unknown_application_frame_closes_with_1002() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let rt = mesh_rt();
    assert_eq!(ready_mesh(&leaf).kind, CredentialKind::Member);
    for unknown in ["nope", "deliver", "list", "herdr"] {
        let mut established = dial_on(&rt, local_identity(&leaf), &addr, 0).unwrap();
        wait_peer_state(&root, "connected");
        let code = rt.block_on(async {
            established
                .send_text(&format!(r#"{{"type":"{unknown}"}}"#))
                .await
                .unwrap();
            established.read_close_code().await
        });
        assert_eq!(code, Some(1002), "missing 1002 close for {unknown}");
        wait_peer_state_for(&root, "disconnected", Duration::from_secs(15));
    }
}

#[test]
fn post_admission_binary_closes_with_1002() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let local = local_identity(&leaf);
    let rt = mesh_rt();
    let mut established = dial_on(&rt, local, &addr, 0).unwrap();
    wait_peer_state(&root, "connected");
    let code = rt.block_on(async {
        established.send_binary(&[1, 2, 3]).await.unwrap();
        established.read_close_code().await
    });
    assert_eq!(code, Some(1002), "missing 1002 close");
    wait_peer_state_for(&root, "disconnected", Duration::from_secs(15));
}

#[test]
fn fingerprint_and_spki_pins_both_connect() {
    let mut root = Fixture::new();
    let mut by_fp = Fixture::new();
    let mut by_spki = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &by_fp, "fp");
    join_from(&root, &by_spki, "spki");
    let root_fp = fingerprint(ready_mesh(&root).device.spki());
    let root_spki = hex(ready_mesh(&root).device.spki());
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    configure_mesh(
        &by_fp,
        &format!(
        "[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\nkey = '{root_fp}'\n"
    ),
    );
    by_fp.start();
    wait_peer_state(&by_fp, "connected");
    configure_mesh(
        &by_spki,
        &format!(
        "[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\nkey = '{root_spki}'\n"
    ),
    );
    by_spki.start();
    wait_peer_state(&by_spki, "connected");
}

/// A key in `mesh.peers` pins its address to one device. Where another
/// device of the mesh answers, the dial is refused and no link is made,
/// however the key is written.
#[test]
fn a_pinned_address_where_another_device_answers_is_refused() {
    use pi_famulus::intercom::mesh::handshake::HandshakeError;
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    let other = Fixture::new();
    provision_root(&root, "atlas");
    join_from(&root, &leaf, "leaf");
    join_from(&root, &other, "other");
    redeem_member(&root, &leaf);
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    // The address is the root's; the key is that of another member.
    let spki = ready_mesh(&other).device.spki().to_vec();
    let fp = fingerprint(&spki);
    for key in [
        fp.clone(),
        fp.to_uppercase(),
        hex(&spki),
        hex(&spki).to_uppercase(),
    ] {
        configure_mesh(
            &leaf,
            &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\nkey = '{key}'\n"),
        );
        leaf.start();
        let rows = wait_status_rows(
            &leaf,
            "a dial that another device answered was not refused",
            |rows| rows.len() == 1 && rows[0]["state"] == "backoff",
        );
        let row = &rows[0];
        assert_eq!(
            row["reason"],
            format!("{:?}", HandshakeError::UnexpectedPeer).as_str(),
            "{key}: {row}"
        );
        assert!(
            row["pinned"] == true && row["fingerprint"] == fp.as_str(),
            "{key}: {row}"
        );
        // The address is dialled again, and refused again.
        let refused = |fixture: &Fixture| failed_dials(fixture, &addr);
        let before = refused(&leaf);
        assert!(
            before > 0,
            "{key}: the log does not show the refused dial:\n{}",
            leaf.manager_log()
        );
        step_until(&leaf, 10_000, "the address was not dialled again", |_| {
            refused(&leaf) > before
        });
        for fixture in [&root, &leaf] {
            let mesh = &daemon_status(fixture)["mesh"];
            assert!(
                no_connected_link(fixture) && mesh["meshLinks"] == 0,
                "{key}: {mesh}"
            );
        }
        leaf.stop();
    }
}

/// The configuration refuses a key that is neither a fingerprint nor a
/// public key. A peer book that was edited by hand can give an address
/// one. The address is not dialled without a pin, as one that has no key
/// is: no link is made, and its row says what is wrong with the key and
/// what to do. It is not tried again, and what the row says to do works.
#[test]
fn an_address_whose_key_in_the_peer_book_gives_no_pin_is_not_dialled() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "atlas");
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    // Both listen on reserved ports: nothing outside this test dials them,
    // and each handshake they count is one of the two machines' own.
    let [at_root, at_leaf] =
        std::array::from_fn(|_| reserve_addr().local_addr().unwrap().to_string());
    configure_mesh(&root, &format!("[mesh]\nlisten = '{at_root}'\n"));
    root.start();
    let addr = wait_listening(&root);
    let book = json!({"version":1,"peers":[{
        "fingerprint":"zz",
        "name":"someone",
        "addresses":[{"addr":addr,"source":"handshake","lastSeenMs":1}],
    }]});
    fs::write(
        leaf.root.join("state/mesh/mesh-peers.json"),
        serde_json::to_vec(&book).unwrap(),
    )
    .unwrap();
    configure_mesh(&leaf, &format!("[mesh]\nlisten = '{at_leaf}'\n"));
    leaf.start();
    let refused = |rows: &[Value]| {
        rows.len() == 1 && rows[0]["state"] == "backoff" && rows[0].get("retry_at_ms").is_none()
    };
    let rows = wait_status_rows(
        &leaf,
        "the address was dialled without a pin, or is tried again",
        refused,
    );
    let reason = rows[0]["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("neither a device fingerprint nor a public key"),
        "{}",
        rows[0]
    );
    assert_eq!(
        failed_dials(&leaf, &addr),
        1,
        "the refusal is logged once:\n{}",
        leaf.manager_log()
    );
    // The dialer keeps the key it started with, so the address is not tried
    // again: not after the longest wait between two dials, and not when a
    // reconnect is asked for.
    leaf.let_pass(40_000);
    manager_conn(&leaf).request_ok(json!({"type":"messaging_reconnect"}));
    let (ok, stdout, stderr) = run_cli(&leaf, &["mesh", "reconnect"]);
    assert!(
        !ok && stderr.contains("nothing to reconnect: no mesh peer to dial"),
        "{stdout}{stderr}"
    );
    leaf.let_pass(5_000);
    assert_eq!(
        failed_dials(&leaf, &addr),
        1,
        "the address was tried again:\n{}",
        leaf.manager_log()
    );
    assert!(
        refused(&mesh_status_rows(&leaf)),
        "{:?}",
        mesh_status_rows(&leaf)
    );
    for fixture in [&root, &leaf] {
        let mesh = &daemon_status(fixture)["mesh"];
        assert!(
            no_connected_link(fixture) && mesh["meshLinks"] == 0 && mesh["handshakes"] == 0,
            "{mesh}"
        );
    }
    let text = mesh_status_text(&leaf);
    assert!(
        text.contains(&format!("err={reason}")) && reason.contains("mesh peers rm"),
        "{text}"
    );
    // What the row says to do: the address is forgotten, and no longer listed.
    let (ok, _, stderr) = run_cli(&leaf, &["mesh", "peers", "rm", &addr]);
    assert!(ok, "{stderr}");
    wait_status_rows(
        &leaf,
        "the address is still listed after `mesh peers rm`",
        |rows| rows.is_empty(),
    );
}

#[test]
fn pre_admission_cap_one_does_not_block_a_second_member() {
    let mut root = Fixture::new();
    let mut a = Fixture::new();
    let mut b = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &a, "a");
    join_from(&root, &b, "b");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start_with(&[], &[("PI_FAMULUS_MESH_PRE_ADMISSION", "1")]);
    let addr = wait_listening(&root);
    configure_mesh(&a, &format!("[mesh]\n[[mesh.peers]]\naddress = '{addr}'\n"));
    a.start();
    wait_peer_state(&a, "connected");
    root.let_pass(250);
    configure_mesh(&b, &format!("[mesh]\n[[mesh.peers]]\naddress = '{addr}'\n"));
    b.start();
    let deadline = root.deadline(TIMEOUT);
    loop {
        if daemon_status(&b)["mesh"]["peers"]
            .as_array()
            .unwrap_or(&vec![])
            .iter()
            .any(|peer| {
                peer["state"]
                    .as_str()
                    .is_some_and(|state| state.starts_with("connected"))
            })
        {
            break;
        }
        assert!(
            deadline.alive(),
            "second member never connected: {} {}",
            daemon_status(&b),
            daemon_status(&root)
        );
        root.tick_within(&deadline);
        b.tick_within(&deadline);
    }
}

#[test]
fn idle_tcp_is_dropped_at_the_first_byte_deadline() {
    let mut root = Fixture::new();
    provision_root(&root, "rooty");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let mut idle = TcpStream::connect(&addr).unwrap();
    idle.set_read_timeout(Some(RESPONSE_TIMEOUT)).unwrap();
    // The deadline starts when the accepted connection's task arms its clock
    // sleep, not when connect(2) returns. Under load the old fixture could
    // advance first and make a correct deadline appear late.
    let armed_by = Instant::now() + RESPONSE_TIMEOUT;
    loop {
        let status =
            common::clock_request(&root.root.join("manager"), json!({"type":"clock_status"}));
        if status["pending"].as_array().is_some_and(|pending| {
            pending
                .iter()
                .any(|timer| timer["label"] == "intercom-mesh-clienthello")
        }) {
            break;
        }
        assert!(
            Instant::now() < armed_by,
            "first-byte deadline never armed: {status}"
        );
        thread::sleep(Duration::from_millis(5));
    }
    root.let_pass(FIRST_BYTE_MS + 250);
    let mut buf = [0u8; 8];
    match idle.read(&mut buf) {
        Ok(0) => {}
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe
            ) => {}
        other => panic!("idle TCP survived the first-byte deadline: {other:?}"),
    }
}

#[test]
fn one_ip_cannot_block_a_member_from_another_loopback() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    let dest: std::net::SocketAddr = addr.parse().unwrap();
    let mut held = Vec::new();
    for _ in 0..2 {
        let stream = TcpStream::connect(dest).unwrap();
        stream.set_nonblocking(true).unwrap();
        held.push(stream);
    }
    let rt = mesh_rt();
    let local = local_identity(&leaf);
    let result = rt.block_on(async {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        if socket.bind("127.0.0.2:0".parse().unwrap()).is_err() {
            return None;
        }
        let tcp = socket.connect(dest).await.unwrap();
        let _ = tcp.set_nodelay(true);
        Some(dial(tcp, local, None, 0).await)
    });
    let Some(established) = result else {
        eprintln!("skip: 127.0.0.2 is not usable as a source address");
        return;
    };
    assert!(established.is_ok(), "{}", established.err().unwrap());
    wait_peer_state(&root, "connected");
    drop(held);
}

#[test]
fn mesh_configured_without_identity_is_inactive_and_skips_legacy() {
    let mut fixture = Fixture::new();
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let server = format!("http://{}", probe.local_addr().unwrap());
    let bind = reserve_addr();
    let addr = bind.local_addr().unwrap().to_string();
    configure_mesh(&fixture, &format!("[mesh]\nlisten = '{addr}'\n"));
    let path = fixture.root.join("client.toml");
    let mut text = fs::read_to_string(&path).unwrap();
    text = text.replacen(
        "[mesh]",
        &format!("server = '{server}'\ntoken = 'legacy-token'\n[mesh]"),
        1,
    );
    fs::write(&path, text).unwrap();
    fixture.start();
    let status = daemon_status(&fixture);
    assert_eq!(status["mesh"]["state"], "inactive", "{status}");
    assert_eq!(status["mesh"]["reason"], "absent", "{status}");
    assert!(status["mesh"].get("legacyRelay").is_none(), "{status}");
    let mut manager = manager_status_connection(&fixture);
    let manager_status = manager.request_ok(json!({"type":"status"}));
    // Not an error: without a relay, a machine with no identity is local-only.
    assert_eq!(
        manager_status["messaging"]["state"], "localOnly",
        "{manager_status}"
    );
    assert_eq!(
        manager_status["messaging"]["mesh_state"], "inactive",
        "{manager_status}"
    );
    assert_eq!(
        manager_status["messaging"]["name"], "fixture-host",
        "{manager_status}"
    );
    assert_eq!(
        manager_status["messaging"]["connected_peers"], 0,
        "{manager_status}"
    );
    assert!(
        manager_status["messaging"].get("error").is_none(),
        "{manager_status}"
    );
    assert!(
        std::net::TcpListener::bind(&addr).is_ok(),
        "inactive mesh bound listen"
    );
    fixture.let_pass(5_000);
    thread::sleep(Duration::from_secs(3));
    probe.set_nonblocking(true).unwrap();
    assert!(
        probe.accept().is_err(),
        "legacy started beside inactive mesh"
    );
}

#[test]
fn disable_during_handshake_leaves_no_link() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    let gate = root.root.join("admit.gate");
    let gate_s = gate.to_string_lossy().into_owned();
    root.start_with(&[], &[("PI_FAMULUS_MESH_ADMIT_GATE", &gate_s)]);
    let addr = wait_listening(&root);
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    leaf.start_with(&[], &[("PI_FAMULUS_MESH_ADMIT_GATE", &gate_s)]);
    let deadline = root.deadline(TIMEOUT);
    loop {
        if daemon_status(&leaf)["mesh"]["handshakes"]
            .as_u64()
            .unwrap_or(0)
            >= 1
        {
            break;
        }
        assert!(deadline.alive(), "in-flight handshake never started");
        root.tick_within(&deadline);
        leaf.tick_within(&deadline);
    }
    root.stop();
    fs::write(&gate, b"go").unwrap();
    thread::sleep(Duration::from_millis(100));
    assert!(TcpStream::connect(&addr).is_err());
    assert!(no_connected_link(&leaf), "{}", daemon_status(&leaf));
}

#[test]
fn leave_without_restart_makes_mesh_inactive() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    leaf.start();
    wait_peer_state(&leaf, "connected");
    let output = root.run(&["mesh", "leave", "--yes", "--forget-root"]);
    assert_cli_ok(&output);
    let deadline = root.deadline(TIMEOUT);
    loop {
        let status = daemon_status(&root);
        if status["mesh"]["state"] == "inactive" {
            assert!(no_connected_link(&root), "{status}");
            return;
        }
        assert!(
            deadline.alive(),
            "leave did not inactivate mesh: {status} log={}",
            root.log()
        );
        root.tick_within(&deadline);
    }
}

fn configured_peer_state(fixture: &Fixture) -> String {
    daemon_status(fixture)["mesh"]["peers"]
        .as_array()
        .and_then(|peers| {
            peers.iter().find_map(|peer| {
                (peer["configured"] == true)
                    .then(|| peer["state"].as_str().unwrap_or_default().to_string())
            })
        })
        .unwrap_or_default()
}

fn connect_leaf_to_root(root: &mut Fixture, leaf: &mut Fixture) {
    provision_root(root, "rooty");
    join_from(root, leaf, "leaf");
    let bind = reserve_addr();
    let addr = bind.local_addr().unwrap().to_string();
    configure_mesh(root, &format!("[mesh]\nlisten = '{addr}'\n"));
    root.start();
    wait_listening(root);
    // A reverse dial by the restarted root would bypass the leaf's backoff.
    configure_mesh(
        leaf,
        &format!("[mesh]\nlisten = ''\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    leaf.start();
    wait_peer_state(leaf, "connected");
    wait_peer_state(root, "connected");
}

#[test]
fn redial_after_link_ends_follows_backoff() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    connect_leaf_to_root(&mut root, &mut leaf);

    // Teardown publishes "disconnected" before the dialer starts its wait.
    // Keep the clock still until it arms, and while the real TCP dial runs.
    let dial_timer = |ms| {
        wait_peer_state_wall(&leaf, "disconnected");
        wait_timer(&leaf, "intercom-mesh-dial", ms);
    };
    root.stop();
    dial_timer(1_000);
    leaf.let_pass(250);
    assert_eq!(
        configured_peer_state(&leaf),
        "disconnected",
        "redial without wait after a short Up: {}",
        daemon_status(&leaf)
    );

    // Exactly one failed dial doubles the base to two seconds.
    leaf.let_pass(750);
    wait_peer_state_wall(&leaf, "backoff");
    wait_dialer_asleep(&leaf);

    root.start();
    wait_peer_state(&leaf, "connected");
    wait_peer_state(&root, "connected");
    leaf.let_pass(5_000);
    root.stop();
    dial_timer(2_000);
    leaf.let_pass(1_250);
    assert_eq!(
        configured_peer_state(&leaf),
        "disconnected",
        "backoff base reset after a link that lived <30s: {}",
        daemon_status(&leaf)
    );

    root.start();
    wait_peer_state(&leaf, "connected");
    wait_peer_state(&root, "connected");
    leaf.let_pass(31_000);
    root.stop();
    dial_timer(1_000);
    leaf.let_pass(1_000);
    wait_peer_state_wall(&leaf, "backoff");
}

#[test]
fn leftover_relay_settings_are_ignored_and_do_not_dial() {
    let mut fixture = Fixture::new();
    let probe = TcpListener::bind("127.0.0.1:0").unwrap();
    probe.set_nonblocking(true).unwrap();
    let server = format!("http://{}", probe.local_addr().unwrap());
    fixture.config(&format!("server = '{server}'\ntoken = 'leftover-token'\n"));
    let path = fixture.root.join("client.toml");
    let text = fs::read_to_string(&path)
        .unwrap()
        .replace("local_only = true", "local_only = false");
    fs::write(&path, text).unwrap();
    fixture.start();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        assert!(
            probe.accept().is_err(),
            "leftover server accepted a connection"
        );
        thread::sleep(Duration::from_millis(20));
    }
    let mut sender = fixture.plugin("sender", "idle");
    let mut target = fixture.plugin("target", "idle");
    sender.ok(json!({"op":"send","to":"pi/target","body":"local-leftover"}));
    assert_eq!(target.event("deliver")["body"], "local-leftover");
    let status = daemon_status(&fixture);
    let ignored = status["legacyRelayIgnored"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        ignored.iter().any(|k| k == "server"),
        "server not reported ignored: {status}"
    );
    assert!(
        ignored.iter().any(|k| k == "token"),
        "token not reported ignored: {status}"
    );
    let logs = [
        fixture.root.join("serve.log"),
        fixture.root.join("manager/manager.log"),
        fixture.root.join("manager/daemon.stderr"),
    ]
    .iter()
    .map(|path| fs::read_to_string(path).unwrap_or_default())
    .collect::<Vec<_>>()
    .join("\n");
    assert!(logs.contains("leftover relay settings ignored"), "{logs}");
}

/// A root device and two members joined to it, named as given. Both members
/// are admitted and their links are up on the root before this returns:
/// `--machine` is tried on the root, which must know every member by then.
fn named_mesh(names: [&str; 3]) -> [Fixture; 3] {
    let mut root = Fixture::new();
    let mut first = Fixture::new();
    let mut second = Fixture::new();
    provision_root(&root, names[0]);
    join_from(&root, &first, names[1]);
    join_from(&root, &second, names[2]);
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    for member in [&mut first, &mut second] {
        configure_mesh(
            member,
            &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
        );
        member.start();
        wait_peer_state(member, "connected");
        wait_member(member);
    }
    for name in &names[1..] {
        wait_connected_peer(&root, name);
    }
    [root, first, second]
}

fn wait_connected_peer(fixture: &Fixture, name: &str) {
    let deadline = fixture.deadline(TIMEOUT);
    loop {
        let status = daemon_status(fixture);
        let connected = status["mesh"]["peers"].as_array().is_some_and(|peers| {
            peers.iter().any(|peer| {
                peer["name"] == name
                    && peer["state"]
                        .as_str()
                        .is_some_and(|state| state.starts_with("connected"))
            })
        });
        if connected {
            return;
        }
        assert!(deadline.alive(), "peer {name} never connected: {status}");
        fixture.tick_within(&deadline);
    }
}

/// Register one idle pi session on `owner` and wait until `viewer` lists it.
fn publish(owner: &Fixture, viewer: &Fixture, id: &str) -> Peer {
    let peer = owner.plugin(id, "idle");
    owner.let_pass(500);
    wait_listed_on(viewer, &format!("pi/{id}"), &[owner]);
    peer
}

/// One CLI run as the user sees it: whether it exited 0, stdout, stderr.
fn run_cli(fixture: &Fixture, args: &[&str]) -> (bool, String, String) {
    let output = fixture.run(args);
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// The session ids `agents --machine <name>` prints. It must exit 0.
fn agents_on(fixture: &Fixture, name: &str) -> Vec<String> {
    let (ok, stdout, stderr) = run_cli(fixture, &["agents", "--machine", name]);
    assert!(ok, "agents --machine {name} failed: {stderr}");
    stdout
        .lines()
        .map(|line| line.split('\t').next().unwrap_or_default().to_string())
        .collect()
}

/// The machine names an error lists after `marker`, sorted.
fn listed_machines(stderr: &str, marker: &str) -> Vec<String> {
    let mut names: Vec<String> = stderr
        .split_once(marker)
        .unwrap_or_else(|| panic!("no {marker:?} in {stderr:?}"))
        .1
        .trim()
        .split(", ")
        .map(str::to_string)
        .collect();
    names.sort();
    names
}

#[test]
fn agents_shows_the_machine_of_local_and_remote_sessions() {
    let [root, minis, leaf] = named_mesh(["atlas", "minis", "Leaf.local"]);
    let _atlas = root.plugin("atlas-session", "idle");
    let _minis = publish(&minis, &root, "minis-session");
    let _leaf = publish(&leaf, &root, "leaf-session");
    let directory = root.sessions();
    let (ok, stdout, stderr) = run_cli(&root, &["agents"]);
    assert!(ok, "{stderr}");
    for (id, machine) in [
        ("pi/atlas-session", "atlas"),
        ("pi/minis-session", "minis"),
        ("pi/leaf-session", "Leaf.local"),
    ] {
        let row = directory.iter().find(|row| row["id"] == id).unwrap();
        let field = |key: &str| row[key].as_str().unwrap_or_default();
        // The columns that were there before keep their content; the
        // machine sits before the working directory.
        let expected = format!(
            "{id}\t{}\t{}\t{machine}\t{}",
            field("name"),
            field("status"),
            field("cwd")
        );
        assert!(
            stdout.lines().any(|line| line == expected),
            "no line {expected:?} in:\n{stdout}"
        );
    }
    let (ok, stdout, stderr) = run_cli(&root, &["agents", "--json"]);
    assert!(ok, "{stderr}");
    let rows: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        rows,
        json!(directory),
        "agents --json is no longer the directory rows"
    );
}

#[test]
fn agents_machine_ignores_case_and_a_trailing_dot_local() {
    let [root, minis, leaf] = named_mesh(["atlas", "minis", "Leaf.local"]);
    let _atlas = root.plugin("atlas-session", "idle");
    let _minis = publish(&minis, &root, "minis-session");
    let _leaf = publish(&leaf, &root, "leaf-session");
    for name in [
        "minis",
        "Minis",
        "MINIS",
        "minis.local",
        "Minis.local",
        "MINIS.LOCAL",
    ] {
        assert_eq!(
            agents_on(&root, name),
            ["pi/minis-session"],
            "--machine {name}"
        );
    }
    for name in [
        "Leaf.local",
        "leaf.local",
        "LEAF.LOCAL",
        "leaf",
        "Leaf",
        "LEAF",
    ] {
        assert_eq!(
            agents_on(&root, name),
            ["pi/leaf-session"],
            "--machine {name}"
        );
    }
    // This machine answers to its own label the same way.
    for name in ["atlas", "Atlas", "atlas.local"] {
        assert_eq!(
            agents_on(&root, name),
            ["pi/atlas-session"],
            "--machine {name}"
        );
    }
    let (ok, stdout, stderr) = run_cli(&root, &["agents", "--json", "--machine", "Minis.local"]);
    assert!(ok, "{stderr}");
    let rows: Value = serde_json::from_str(&stdout).unwrap();
    let expected: Vec<Value> = root
        .sessions()
        .into_iter()
        .filter(|row| row["machine_id"] == "minis")
        .collect();
    assert_eq!(expected.len(), 1, "{expected:?}");
    assert_eq!(
        rows,
        json!(expected),
        "--machine changed the rows of agents --json"
    );
}

#[test]
fn an_unknown_machine_is_an_error_that_lists_the_known_ones() {
    let [root, _minis, _leaf] = named_mesh(["atlas", "minis", "Leaf.local"]);
    let commands: [&[&str]; 7] = [
        &["agents", "--machine", "typo"],
        &["status", "--machine", "typo"],
        &["session", "list", "--machine", "typo"],
        &[
            "session",
            "add",
            "--name",
            "x",
            "--cwd",
            "/tmp",
            "--agent",
            "pi",
            "--machine",
            "typo",
        ],
        &["workspace", "list", "--machine", "typo"],
        &[
            "workspace",
            "add",
            "--name",
            "x",
            "--cwd",
            "/tmp",
            "--machine",
            "typo",
        ],
        &["workspace", "rm", "ws-x", "--machine", "typo"],
    ];
    for args in commands {
        let (ok, stdout, stderr) = run_cli(&root, args);
        assert!(
            !ok,
            "{args:?} exited 0 for an unknown machine (stdout {stdout:?})"
        );
        assert!(stdout.is_empty(), "{args:?} printed {stdout:?}");
        assert!(
            stderr.contains("no machine named 'typo'"),
            "{args:?}: {stderr}"
        );
        assert_eq!(
            listed_machines(&stderr, "known machines: "),
            ["Leaf.local", "atlas", "minis"],
            "{args:?}: {stderr}"
        );
    }
}

#[test]
fn an_ambiguous_machine_names_its_candidates_and_an_exact_label_wins() {
    let [root, plain, _dotted] = named_mesh(["atlas", "box", "Box.local"]);
    let _session = publish(&plain, &root, "box-session");
    for name in ["BOX", "Box", "box.local", "BOX.LOCAL"] {
        let (ok, stdout, stderr) = run_cli(&root, &["agents", "--machine", name]);
        assert!(!ok, "--machine {name} exited 0 (stdout {stdout:?})");
        assert!(stdout.is_empty(), "--machine {name} printed {stdout:?}");
        assert!(stderr.contains("ambiguous"), "--machine {name}: {stderr}");
        assert_eq!(
            listed_machines(&stderr, "candidates: "),
            ["Box.local", "box"],
            "--machine {name}: {stderr}"
        );
    }
    assert_eq!(agents_on(&root, "box"), ["pi/box-session"]);
    // A machine that is known but has no sessions is an ordinary empty result.
    assert_eq!(agents_on(&root, "Box.local"), Vec::<String>::new());
    let (ok, stdout, stderr) = run_cli(&root, &["session", "list", "--machine", "Box.local"]);
    assert!(ok && stdout.is_empty(), "stdout {stdout:?} stderr {stderr}");
}

#[test]
fn status_machine_resolves_names_like_agents() {
    let [root, minis, _leaf] = named_mesh(["atlas", "minis", "Leaf.local"]);
    // A status report names the socket of the daemon that produced it.
    let socket_of = |name: &str| {
        let (ok, stdout, stderr) = run_cli(&root, &["status", "--machine", name, "--json"]);
        assert!(ok, "status --machine {name} failed: {stderr}");
        serde_json::from_str::<Value>(&stdout).unwrap()["socket"].clone()
    };
    for name in ["minis", "Minis", "minis.local", "MINIS.LOCAL"] {
        assert_eq!(
            socket_of(name),
            json!(minis.sock),
            "status --machine {name}"
        );
    }
    for name in ["atlas", "Atlas.local"] {
        assert_eq!(socket_of(name), json!(root.sock), "status --machine {name}");
    }
}

/// A stand-in for the daemon's socket that answers every request with
/// `reply`, a `list` reply as the daemon sends it. It shows the CLI rows that
/// only a relay produces: owned by a device fingerprint, with no machine name.
struct CannedDaemon {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl CannedDaemon {
    fn new(fixture: &Fixture, reply: Value) -> Self {
        let listener = common::bind_private_unix(&fixture.sock);
        listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = stop.clone();
        let worker = thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                let stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Err(_) => break,
                };
                // BSD-derived systems inherit O_NONBLOCK from the listener.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                let mut line = String::new();
                if BufReader::new(&stream).read_line(&mut line).is_err() {
                    continue;
                }
                let Ok(request) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let mut reply = reply.clone();
                reply["id"] = request["id"].clone();
                reply["ok"] = json!(true);
                let mut out = &stream;
                let _ = writeln!(out, "{reply}");
            }
        });
        Self {
            stop,
            worker: Some(worker),
        }
    }
}

impl Drop for CannedDaemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[test]
fn agents_names_a_relayed_session_by_its_peer_label_or_a_short_fingerprint() {
    let fixture = Fixture::new();
    let peer = "ab".repeat(32);
    let stranger = "cd".repeat(32);
    // What the daemon lists when `minis` is a linked mesh peer, one of its
    // sessions is known only through the relay, and another relayed session
    // belongs to a device this machine has no link to.
    let sessions = json!([
        {"id":"pi/direct","name":"direct","harness":"pi","status":"idle","cwd":"/work","machine_id":"minis","machine_name":"minis"},
        {"id":"pi/here","name":"here","harness":"pi","status":"busy","cwd":"/work"},
        {"id":"pi/relayed","name":"relayed","harness":"pi","cwd":"/work","machine_id":peer},
        {"id":"pi/stranger","name":"stranger","harness":"pi","cwd":"/work","machine_id":stranger}
    ]);
    let _daemon = CannedDaemon::new(
        &fixture,
        json!({
            "sessions": sessions,
            "machines": {"local":"alpha@host","label":"atlas","peers":[{"label":"minis","fingerprint":peer}]}
        }),
    );
    let (ok, stdout, stderr) = run_cli(&fixture, &["agents"]);
    assert!(ok, "{stderr}");
    assert_eq!(
        stdout,
        "pi/direct\tdirect\tidle\tminis\t/work\n\
         pi/here\there\tbusy\tatlas\t/work\n\
         pi/relayed\trelayed\t\tminis\t/work\n\
         pi/stranger\tstranger\t\tcdcdcdcdcdcd\t/work\n"
    );
    for name in ["minis", "Minis.local", peer.as_str()] {
        assert_eq!(
            agents_on(&fixture, name),
            ["pi/direct", "pi/relayed"],
            "--machine {name}"
        );
    }
    for name in ["cdcdcdcdcdcd", stranger.as_str()] {
        assert_eq!(
            agents_on(&fixture, name),
            ["pi/stranger"],
            "--machine {name}"
        );
    }
    let (ok, stdout, stderr) = run_cli(&fixture, &["agents", "--machine", "typo"]);
    assert!(
        !ok && stdout.is_empty(),
        "stdout {stdout:?} stderr {stderr}"
    );
    assert_eq!(
        stderr,
        "pi-famulus: no machine named 'typo'; known machines: atlas, cdcdcdcdcdcd, minis\n"
    );
    // The rows themselves are printed as the daemon holds them.
    let (ok, stdout, stderr) = run_cli(&fixture, &["agents", "--json"]);
    assert!(ok, "{stderr}");
    assert_eq!(serde_json::from_str::<Value>(&stdout).unwrap(), sessions);
}

#[test]
fn a_label_this_machine_shares_with_a_peer_selects_the_peer() {
    let fixture = Fixture::new();
    let _daemon = CannedDaemon::new(
        &fixture,
        json!({
            "sessions": [
                {"id":"pi/far","name":"far","harness":"pi","status":"idle","cwd":"/work","machine_id":"minis","machine_name":"minis"},
                {"id":"pi/here","name":"here","harness":"pi","status":"idle","cwd":"/work"}
            ],
            "machines": {"local":"alpha@host","label":"minis","peers":[{"label":"minis","fingerprint":"ab".repeat(32)}]}
        }),
    );
    for name in ["minis", "Minis.local"] {
        assert_eq!(agents_on(&fixture, name), ["pi/far"], "--machine {name}");
    }
    // This machine's own sessions are then reached by its identity.
    assert_eq!(agents_on(&fixture, "alpha@host"), ["pi/here"]);
}

// What a machine is called. In a mesh it is the device name it has there,
// which is also what the other machines call it; `messaging.name` and the
// hostname name a machine that is in no mesh.

/// What `mesh status` says after `identity:`.
fn identity_line(fixture: &Fixture) -> String {
    let (ok, stdout, stderr) = run_cli(fixture, &["mesh", "status"]);
    assert!(ok, "mesh status failed: {stderr}");
    stdout
        .lines()
        .find_map(|line| line.strip_prefix("identity: "))
        .unwrap_or_default()
        .to_string()
}

/// The names `status --json` gives this machine: in the daemon's summary and
/// in its network report.
fn status_names(fixture: &Fixture) -> [Value; 2] {
    let (ok, stdout, stderr) = run_cli(fixture, &["status", "--json"]);
    assert!(ok, "{stderr}");
    let status: Value = serde_json::from_str(&stdout).unwrap();
    [
        status["messaging"]["name"].clone(),
        status["network"]["name"].clone(),
    ]
}

#[test]
fn a_machine_that_leaves_its_mesh_goes_by_its_configured_name_again() {
    let configured = [json!("fixture-host"), json!("fixture-host")];
    // Whether the daemon is told to start its bridge anew, as `mesh leave`
    // tells it, or only finds the identity gone.
    for told in [true, false] {
        let mut root = Fixture::new();
        provision_root(&root, "atlas");
        configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
        root.start();
        wait_listening(&root);
        assert_eq!(status_names(&root), [json!("atlas"), json!("atlas")]);
        if told {
            let (ok, _, stderr) = run_cli(&root, &["mesh", "leave", "--yes", "--forget-root"]);
            assert!(ok, "{stderr}");
        } else {
            leave(&mesh_home(&root), true, true, false).unwrap();
        }
        let deadline = root.deadline(TIMEOUT);
        while status_names(&root) != configured {
            assert!(
                deadline.alive(),
                "the machine kept its mesh name after leaving (told {told}): {:?}",
                status_names(&root)
            );
            root.tick_within(&deadline);
        }
        let (ok, stdout, stderr) = run_cli(&root, &["status", "--tools", "--json"]);
        assert!(ok, "{stderr}");
        let report: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(report["name"], "fixture-host", "{report}");
    }
}

#[test]
fn mesh_status_names_this_machine_by_its_device_name() {
    // Every fixture sets `messaging.name` to `fixture-host`.
    let [root, beta, _gamma] = named_mesh(["atlas", "beta", "gamma"]);
    let line = identity_line(&root);
    assert!(line.starts_with("atlas (root, fp="), "{line}");
    let line = identity_line(&beta);
    assert!(line.starts_with("beta (member, fp="), "{line}");
    let (ok, stdout, stderr) = run_cli(&beta, &["status", "--json"]);
    assert!(ok, "{stderr}");
    let status: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(status["messaging"]["name"], "beta", "{status}");
    assert_eq!(status["network"]["name"], "beta", "{status}");
    let (ok, stdout, stderr) = run_cli(&beta, &["status", "--tools", "--json"]);
    assert!(ok, "{stderr}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["name"], "beta", "{report}");
    // A machine that is in no mesh keeps the name it is configured with.
    let mut alone = Fixture::new();
    alone.start();
    let (ok, stdout, stderr) = run_cli(&alone, &["status", "--json"]);
    assert!(ok, "{stderr}");
    let status: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(status["messaging"]["name"], "fixture-host", "{status}");
    assert_eq!(status["network"]["name"], "fixture-host", "{status}");
    // Nor is a machine named after a mesh it holds an identity for and
    // keeps out of with `localOnly`, whether its daemon runs or not.
    let mut apart = Fixture::new();
    provision_root(&apart, "omega");
    let (ok, stdout, stderr) = run_cli(&apart, &["mesh", "status", "--json"]);
    assert!(ok, "{stderr}");
    let offline: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(offline["name"], "fixture-host", "{offline}");
    apart.start();
    assert_eq!(
        status_names(&apart),
        [json!("fixture-host"), json!("fixture-host")]
    );
}

/// Leave `messaging.name` unset: the fixture is then named after its host.
fn without_configured_name(fixture: &Fixture) {
    configure_mesh(fixture, "");
    let path = fixture.root.join("client.toml");
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("name = 'fixture-host'\n"), "{text}");
    fs::write(path, text.replace("name = 'fixture-host'\n", "")).unwrap();
    fs::create_dir_all(fixture.root.join("state")).unwrap();
}

/// The name `mesh status --json` gives this machine, with no daemon running.
fn offline_device_name(fixture: &Fixture) -> String {
    let (ok, stdout, stderr) = run_cli(fixture, &["mesh", "status", "--json"]);
    assert!(ok, "mesh status --json failed: {stderr}");
    let status: Value = serde_json::from_str(&stdout).unwrap();
    status["name"].as_str().unwrap_or_default().to_string()
}

/// Names that no device may have, each with what the command says about it.
fn unusable_names() -> [(String, &'static str); 4] {
    let breaks = "device name must not contain control characters or line breaks";
    [
        (
            "n".repeat(256),
            "device name must be at most 255 bytes long",
        ),
        ("two\nlines".into(), breaks),
        ("clear\u{1b}[2K".into(), breaks),
        ("next\u{2028}line".into(), breaks),
    ]
}

#[test]
fn mesh_init_and_join_refuse_a_name_no_device_may_have() {
    let root = Fixture::new();
    fs::create_dir_all(root.root.join("state")).unwrap();
    for (name, refusal) in unusable_names() {
        let (ok, stdout, stderr) = run_cli(&root, &["mesh", "init", "--name", &name]);
        assert!(
            !ok && stdout.is_empty(),
            "{name:?}: stdout {stdout:?} stderr {stderr}"
        );
        assert!(stderr.contains(refusal), "{name:?}: {stderr}");
        assert!(
            !root.root.join("state/mesh").exists(),
            "{name:?} left a mesh identity behind"
        );
    }
    // The longest name is taken as it is written.
    let longest = "n".repeat(255);
    let (ok, _, stderr) = run_cli(&root, &["mesh", "init", "--name", &longest]);
    assert!(ok, "{stderr}");
    assert_eq!(ready_mesh(&root).name, longest);

    let (ok, token, stderr) = run_cli(&root, &["mesh", "invite"]);
    assert!(ok, "{stderr}");
    let member = Fixture::new();
    fs::create_dir_all(member.root.join("state")).unwrap();
    for (name, refusal) in unusable_names() {
        let (ok, stdout, stderr) =
            run_cli(&member, &["mesh", "join", token.trim(), "--name", &name]);
        assert!(
            !ok && stdout.is_empty(),
            "{name:?}: stdout {stdout:?} stderr {stderr}"
        );
        assert!(stderr.contains(refusal), "{name:?}: {stderr}");
        assert!(
            !member.root.join("state/mesh").exists(),
            "{name:?} left a mesh identity behind"
        );
    }
    let (ok, _, stderr) = run_cli(&member, &["mesh", "join", token.trim(), "--name", &longest]);
    assert!(ok, "{stderr}");
    assert_eq!(ready_mesh(&member).name, longest);

    // `messaging.name` is held to the same when it is the name.
    let configured = Fixture::new();
    let path = configured.root.join("client.toml");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(
        path,
        text.replace(
            "name = 'fixture-host'",
            &format!("name = '{}'", "c".repeat(256)),
        ),
    )
    .unwrap();
    fs::create_dir_all(configured.root.join("state")).unwrap();
    let (ok, stdout, stderr) = run_cli(&configured, &["mesh", "init"]);
    assert!(
        !ok && stdout.is_empty(),
        "stdout {stdout:?} stderr {stderr}"
    );
    assert!(
        stderr.contains("device name must be at most 255 bytes long"),
        "{stderr}"
    );
    assert!(!configured.root.join("state/mesh").exists());
}

#[test]
fn a_device_named_after_its_host_drops_a_trailing_dot_local() {
    let host = |name: &'static str| [("PI_FAMULUS_TEST_HOSTNAME", name)];
    let created = |fixture: &Fixture, args: &[&str], hostname: &'static str| {
        let output = fixture.run_env(args, &host(hostname));
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        offline_device_name(fixture)
    };
    let root = Fixture::new();
    without_configured_name(&root);
    assert_eq!(created(&root, &["mesh", "init"], "Cube.local"), "Cube");

    let (ok, token, stderr) = run_cli(&root, &["mesh", "invite"]);
    assert!(ok, "{stderr}");
    let member = Fixture::new();
    without_configured_name(&member);
    assert_eq!(
        created(&member, &["mesh", "join", token.trim()], "leaf.local"),
        "leaf"
    );

    // One suffix goes, in any case, and a host that is nothing else keeps it.
    for (hostname, name) in [
        ("nas.local.local", "nas.local"),
        ("Mini.LOCAL", "Mini"),
        (".local", ".local"),
        ("minis", "minis"),
    ] {
        let fixture = Fixture::new();
        without_configured_name(&fixture);
        assert_eq!(
            created(&fixture, &["mesh", "init"], hostname),
            name,
            "host {hostname}"
        );
    }

    // A name that was chosen is used as written.
    let explicit = Fixture::new();
    without_configured_name(&explicit);
    assert_eq!(
        created(
            &explicit,
            &["mesh", "init", "--name", "Box.local"],
            "Cube.local"
        ),
        "Box.local"
    );
    let configured = Fixture::new();
    configure_mesh(&configured, "");
    let path = configured.root.join("client.toml");
    let text = fs::read_to_string(&path).unwrap();
    fs::write(
        path,
        text.replace("name = 'fixture-host'", "name = 'Desk.local'"),
    )
    .unwrap();
    fs::create_dir_all(configured.root.join("state")).unwrap();
    assert_eq!(
        created(&configured, &["mesh", "init"], "Cube.local"),
        "Desk.local"
    );
}

fn device_fp(fixture: &Fixture) -> String {
    fingerprint(ready_mesh(fixture).device.spki())
}

/// Store `name` in a root's registry for the device it knows as `known`. An
/// earlier version stored any name a device joined under.
fn store_registry_name(root: &Fixture, known: &str, name: &str) {
    let path = root.root.join("state/mesh/mesh-registry.json");
    let mut registry: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let members = registry["members"].as_array_mut().unwrap();
    let member = members
        .iter_mut()
        .find(|member| member["name"] == known)
        .unwrap();
    member["name"] = json!(name);
    fs::write(path, serde_json::to_vec(&registry).unwrap()).unwrap();
}

/// A name that moves the cursor up, clears the line and writes another.
const FORGING_NAME: &str = "ghost\n\u{1b}[1A\u{1b}[2Kpi-famulus: nothing fits";

#[test]
fn a_listed_device_name_cannot_forge_or_hide_a_line() {
    let root = Fixture::new();
    provision_root(&root, "atlas");
    // Members are added until two fingerprints begin with the same digit:
    // that digit, as a device, fits both.
    let mut members: Vec<(String, String)> = Vec::new();
    let (forger, other) = loop {
        let member = Fixture::new();
        let name = format!("m{}", members.len());
        join_from(&root, &member, &name);
        redeem_member(&root, &member);
        let fp = device_fp(&member);
        if let Some((_, twin)) = members.iter().find(|(_, twin)| twin[..1] == fp[..1]) {
            break ((name, fp.clone()), twin.clone());
        }
        members.push((name, fp));
    };
    store_registry_name(&root, &forger.0, FORGING_NAME);

    let (ok, stdout, stderr) = run_cli(&root, &["mesh", "revoke", &other[..1]]);
    assert!(
        !ok && stdout.is_empty(),
        "stdout {stdout:?} stderr {stderr}"
    );
    assert!(stderr.contains("ambiguous device"), "{stderr}");
    assert!(
        !stderr.contains('\u{1b}'),
        "an escape sequence reached the terminal: {stderr:?}"
    );
    assert_eq!(stderr.trim_end().lines().count(), 1, "{stderr:?}");
    let listed = format!("ghost[1A[2Kpi-famulus: nothing fits ({})", &forger.1[..12]);
    assert!(stderr.contains(&listed), "{stderr:?}");
    assert!(
        stderr.contains(&format!("({})", &other[..12])),
        "{stderr:?}"
    );
}

/// A device the root turns away after its `mesh join` has reported success
/// is told nothing. The root's log says which device it was and why.
#[test]
fn the_root_logs_which_device_it_did_not_admit_and_why() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "atlas");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    let gate = root.root.join("admit.gate");
    root.start_with(
        &[],
        &[("PI_FAMULUS_MESH_ADMIT_GATE", &gate.to_string_lossy())],
    );
    let addr = wait_listening(&root);
    // The invite is good for an hour, and for the five minutes by which two
    // clocks may differ. It runs out after the handshake and before the root
    // admits the device.
    let rt = mesh_rt();
    let mut link = dial_on(&rt, local_identity(&leaf), &addr, 0).unwrap();
    let later = json!({"type":"clock_advance","ms":3_900_000});
    super::common::clock_request(&root.root.join("manager"), later);
    fs::write(&gate, b"go").unwrap();
    assert!(closed(&rt, &mut link), "the root kept the connection");
    let line = format!(
        "root refused mesh admission of {}: invite has expired",
        device_fp(&leaf)
    );
    assert!(root.manager_log().contains(&line), "{}", root.manager_log());
}

/// A device the root has not admitted can leave and join again with the
/// invite it used, under another name.
#[test]
fn a_device_not_yet_admitted_joins_again_with_the_same_invite() {
    use pi_famulus::intercom::mesh::identity::RootAuthority;
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "atlas");
    fs::create_dir_all(leaf.root.join("state")).unwrap();
    let token = invite(&mesh_home(&root), Some("1h"), false, 0)
        .unwrap()
        .stdout;
    join(&mesh_home(&leaf), &token, Some("leaf"), 0).unwrap();
    leave(&mesh_home(&leaf), true, false, false).unwrap();
    join(&mesh_home(&leaf), &token, Some("twig"), 0).unwrap();
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    leaf.start();
    wait_member(&leaf);
    let members = RootAuthority::load(&root.root.join("state/mesh"))
        .unwrap()
        .list();
    let names: Vec<&str> = members.iter().map(|member| member.name.as_str()).collect();
    assert_eq!(names, ["atlas", "twig"]);
}

#[test]
fn a_recorded_peer_cannot_forge_or_hide_a_line() {
    // What a machine records of a peer comes from an invite or from other
    // machines.
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.root.join("state/mesh")).unwrap();
    let book = json!({"version":1,"peers":[{
        "fingerprint":"ab".repeat(32),
        "name":FORGING_NAME,
        "addresses":[{"addr":"192.0.2.7:7447\u{1b}[2K","source":"invite","lastSeenMs":0}],
    }]});
    let path = fixture.root.join("state/mesh/mesh-peers.json");
    fs::write(path, serde_json::to_vec(&book).unwrap()).unwrap();
    let (ok, stdout, stderr) = run_cli(&fixture, &["mesh", "peers", "ls"]);
    assert!(ok, "{stderr}");
    assert!(
        !stdout.contains('\u{1b}'),
        "an escape sequence reached the terminal: {stdout:?}"
    );
    assert_eq!(
        stdout.trim_end(),
        "recorded    ghost[1A[2Kpi-famulus: nothing fits  fp=abababababab  addrs=192.0.2.7:7447[2K (invite)"
    );
}

/// `mesh peers rm <address>` forgets the record that lists the address, or
/// the device whose last link came from that IP, and no other record. A
/// record of an address that was only heard of, as a LAN beacon leaves one,
/// has no fingerprint, and it is not the only one of that kind; a device
/// that another machine passed on may have no name. A device chooses its
/// own name, which can be the address or the IP of another: a name names no
/// record to forget, and neither does a fingerprint.
#[test]
fn peers_rm_forgets_the_record_of_that_address_and_no_other() {
    use pi_famulus::intercom::mesh::peers::{load_peers, record_connected};
    let fixture = Fixture::new();
    provision_root(&fixture, "atlas");
    let state = fixture.root.join("state");
    let fp = |letter: &str| letter.repeat(64);
    seen_on_lan(&fixture, "127.0.0.1:1");
    seen_on_lan(&fixture, "127.0.0.1:2");
    recorded_for(&fixture, &fp("b"), "", "127.0.0.1:3");
    // castle has linked: its record has the IP that link came from.
    record_connected(
        &state,
        &fp("c"),
        "castle",
        Some("127.0.0.9"),
        &["127.0.0.1:4".to_string()],
        "handshake",
        1,
    )
    .unwrap();
    // Two devices that go by the address of the third record and by the IP
    // of the fourth.
    recorded_for(&fixture, &fp("d"), "127.0.0.1:3", "127.0.0.1:5");
    recorded_for(&fixture, &fp("e"), "127.0.0.9", "127.0.0.1:6");
    // The name and the first address of every record.
    let recorded = || -> Vec<(String, String)> {
        load_peers(&state)
            .peers
            .iter()
            .map(|peer| (peer.name.clone(), peer.addresses[0].addr.clone()))
            .collect()
    };
    let named = |name: &str, address: &str| (name.to_string(), address.to_string());
    let mut left = vec![
        named("", "127.0.0.1:1"),
        named("", "127.0.0.1:2"),
        named("", "127.0.0.1:3"),
        named("castle", "127.0.0.1:4"),
        named("127.0.0.1:3", "127.0.0.1:5"),
        named("127.0.0.9", "127.0.0.1:6"),
    ];
    assert_eq!(recorded(), left);
    // A name, in any case, and a fingerprint name nothing to forget.
    for given in ["castle", "CASTLE", fp("c").as_str(), fp("C").as_str()] {
        let (ok, stdout, stderr) = run_cli(&fixture, &["mesh", "peers", "rm", given]);
        assert!(!ok && stdout.is_empty(), "{given}: {stdout}");
        assert_eq!(
            stderr.trim(),
            format!("pi-famulus: peer {given:?} not found in config or peer book")
        );
        assert_eq!(recorded(), left, "{given}");
    }
    // An address heard on the LAN, an address of a device, and the IP the
    // last link of a device came from: each forgets one record.
    for (given, forgotten) in [("127.0.0.1:1", 0), ("127.0.0.1:3", 1), ("127.0.0.9", 1)] {
        let (ok, stdout, stderr) = run_cli(&fixture, &["mesh", "peers", "rm", given]);
        assert!(ok, "{given}: {stderr}");
        assert_eq!(stdout.trim(), format!("removed peer {given}"));
        left.remove(forgotten);
        assert_eq!(
            recorded(),
            left,
            "more or less than the record of {given} was forgotten"
        );
    }
}

/// `mesh peers rm` says so when the peer book cannot be changed, and does
/// not answer that the address was not found.
#[test]
fn peers_rm_says_why_the_peer_book_was_not_changed() {
    use pi_famulus::intercom::mesh::peers::load_peers;
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skip: a directory that may not be written does not stop root");
        return;
    }
    let fixture = Fixture::new();
    provision_root(&fixture, "atlas");
    recorded_for(&fixture, &"b".repeat(64), "minis", "127.0.0.1:3");
    let mesh = fixture.root.join("state/mesh");
    let writable = fs::metadata(&mesh).unwrap().permissions();
    fs::set_permissions(&mesh, fs::Permissions::from_mode(0o500)).unwrap();
    let (ok, stdout, stderr) = run_cli(&fixture, &["mesh", "peers", "rm", "127.0.0.1:3"]);
    fs::set_permissions(&mesh, writable).unwrap();
    assert!(!ok && stdout.is_empty(), "{stdout}");
    assert!(
        stderr.contains("127.0.0.1:3") && !stderr.contains("not found"),
        "{stderr}"
    );
    assert!(
        stderr.to_lowercase().contains("permission denied"),
        "{stderr}"
    );
    assert_eq!(
        load_peers(&fixture.root.join("state")).peers.len(),
        1,
        "the record is still there"
    );
}

/// An address that is in the configuration and in the peer book, which
/// cannot be changed: `mesh peers rm` says that only the first is done.
#[test]
fn peers_rm_says_that_only_the_configuration_was_changed() {
    use pi_famulus::intercom::mesh::peers::load_peers;
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skip: a directory that may not be written does not stop root");
        return;
    }
    let fixture = Fixture::new();
    provision_root(&fixture, "atlas");
    configure_mesh(
        &fixture,
        "[mesh]\n[[mesh.peers]]\naddress = '127.0.0.1:3'\n",
    );
    recorded_for(&fixture, &"b".repeat(64), "minis", "127.0.0.1:3");
    let mesh = fixture.root.join("state/mesh");
    let writable = fs::metadata(&mesh).unwrap().permissions();
    fs::set_permissions(&mesh, fs::Permissions::from_mode(0o500)).unwrap();
    let (ok, stdout, stderr) = run_cli(&fixture, &["mesh", "peers", "rm", "127.0.0.1:3"]);
    fs::set_permissions(&mesh, writable).unwrap();
    let config = fs::read_to_string(fixture.root.join("manager/config.json")).unwrap();
    let config: Value = serde_json::from_str(&config).unwrap();
    assert_eq!(
        config["messaging"]["mesh"]["peers"],
        json!([]),
        "the configuration still has the address"
    );
    assert_eq!(
        load_peers(&fixture.root.join("state")).peers.len(),
        1,
        "the record is still there"
    );
    assert!(
        !ok && stdout.is_empty(),
        "ok={ok} stdout={stdout:?} stderr={stderr:?}"
    );
    assert!(
        stderr.contains("127.0.0.1:3 was removed from the configuration"),
        "{stderr}"
    );
    assert!(
        stderr.contains("the peer book could not be changed"),
        "{stderr}"
    );
    assert!(
        stderr.to_lowercase().contains("permission denied"),
        "{stderr}"
    );
}

/// `mesh peers ls` shows the start of a device's fingerprint after `fp=`,
/// and `mesh rename` takes those characters for the device. A key that is
/// written as a public key begins alike for every device: in `mesh.peers`,
/// and in a peer book that was edited by hand.
#[test]
fn peers_ls_shows_the_fingerprint_of_a_peer_given_by_its_public_key() {
    let root = Fixture::new();
    let first = Fixture::new();
    let second = Fixture::new();
    provision_root(&root, "atlas");
    for (member, name) in [(&first, "box"), (&second, "crate")] {
        join_from(&root, member, name);
        redeem_member(&root, member);
    }
    let keys = [
        hex(ready_mesh(&first).device.spki()),
        hex(ready_mesh(&second).device.spki()).to_uppercase(),
    ];
    configure_mesh(
        &root,
        &format!(
            "[mesh]\n[[mesh.peers]]\naddress = '127.0.0.1:1'\nkey = '{}'\n[[mesh.peers]]\naddress = '127.0.0.1:2'\nkey = '{}'\n",
            keys[0], keys[1]
        ),
    );
    let book = json!({"version":1,"peers":[{
        "fingerprint":keys[0],
        "name":"box",
        "addresses":[{"addr":"127.0.0.1:3","source":"handshake","lastSeenMs":1}],
    }]});
    fs::write(
        root.root.join("state/mesh/mesh-peers.json"),
        serde_json::to_vec(&book).unwrap(),
    )
    .unwrap();
    let (ok, stdout, stderr) = run_cli(&root, &["mesh", "peers", "ls"]);
    assert!(ok, "{stderr}");
    // Two configured lines and a recorded one.
    fn after_fp(line: &str) -> Option<&str> {
        line.split("fp=").nth(1)?.split_whitespace().next()
    }
    let shown: Vec<&str> = stdout.lines().filter_map(after_fp).collect();
    let (first, second) = (device_fp(&first), device_fp(&second));
    assert_eq!(
        shown,
        [&first[..12], &second[..12], &first[..12]],
        "{stdout}"
    );
    let (renamed, _) = mesh_rename(&root, &[shown[1], "chest"]);
    assert_eq!(renamed, format!("renamed {} from crate to chest", shown[1]));
    // `--json` gives the configuration as it is written.
    let (ok, stdout, stderr) = run_cli(&root, &["mesh", "peers", "ls", "--json"]);
    assert!(ok, "{stderr}");
    let listed: Value = serde_json::from_str(&stdout).unwrap();
    let written: Vec<&str> = listed["configured"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|peer| peer["key"].as_str())
        .collect();
    assert_eq!(written, keys, "{stdout}");
}

#[test]
fn a_name_two_devices_answer_to_lists_them_with_their_fingerprints() {
    let root = Fixture::new();
    let lower = Fixture::new();
    let upper = Fixture::new();
    provision_root(&root, "atlas");
    for (member, name) in [(&lower, "twin"), (&upper, "Twin")] {
        join_from(&root, member, name);
        redeem_member(&root, member);
    }
    // A device name is matched without regard to case.
    let (ok, stdout, stderr) = run_cli(&root, &["mesh", "revoke", "twin"]);
    assert!(
        !ok && stdout.is_empty(),
        "stdout {stdout:?} stderr {stderr}"
    );
    assert!(stderr.contains("ambiguous device \"twin\""), "{stderr}");
    let mut candidates = [
        format!("twin ({})", &device_fp(&lower)[..12]),
        format!("Twin ({})", &device_fp(&upper)[..12]),
    ];
    candidates.sort();
    assert_eq!(
        listed_machines(&stderr, "candidates: "),
        candidates,
        "{stderr}"
    );
    // A fingerprint as it is listed names one of the two.
    let (ok, stdout, stderr) = run_cli(&root, &["mesh", "revoke", &device_fp(&upper)[..12]]);
    assert!(ok, "{stderr}");
    assert_eq!(stdout.trim(), format!("revoked {}", device_fp(&upper)));
}

/// A device presents a credential it has stored even when the link that
/// brought the credential closes before it has been presented.
#[test]
fn a_stored_credential_is_presented_after_the_link_that_brought_it_closed() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    let third = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    join_from(&root, &third, "third");
    redeem_member(&root, &third);
    let addr_root = reserve_addr().local_addr().unwrap().to_string();
    configure_mesh(&root, &format!("[mesh]\nlisten = '{addr_root}'\n"));
    let rt = mesh_rt();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let addr_third = listener.local_addr().unwrap();
    configure_mesh(
        &leaf,
        &format!(
            "[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr_root}'\n[[mesh.peers]]\naddress = '{addr_third}'\n"
        ),
    );
    // While the hold file exists, the leaf stops between storing a
    // credential and presenting it.
    let hold = leaf.root.join("hold-present");
    root.start();
    wait_listening(&root);
    leaf.start_with(
        &[],
        &[("PI_FAMULUS_MESH_HOLD_PRESENT", hold.to_str().unwrap())],
    );
    wait_member(&leaf);
    // The third machine, played by the test, is linked to the leaf.
    let mut link = accept_dial(&rt, &listener, &third);
    wait_peer_state(&root, "connected");
    let before = ready_mesh(&leaf).not_after;

    // Past the half-life of the leaf's credential the root sends a renewal.
    // The leaf stores it and is held there.
    fs::write(&hold, []).unwrap();
    for fixture in [&leaf, &root] {
        super::common::clock_request(
            &fixture.root.join("manager"),
            json!({"type":"clock_advance","ms":4 * 86_400_000_u64}),
        );
    }
    let deadline = leaf.deadline(TIMEOUT);
    while daemon_status(&leaf)["mesh"]["credentialNotAfter"]
        .as_u64()
        .unwrap_or(0)
        <= before
    {
        assert!(
            deadline.alive(),
            "the renewal never reached the leaf: {}",
            daemon_status(&leaf)
        );
        answer_pings(&rt, &mut link);
        leaf.tick_within(&deadline);
        root.tick_within(&deadline);
    }
    let renewed = ready_mesh(&leaf);
    assert!(renewed.not_after > before);

    // The link to the root closes, and only then is the leaf let go.
    root.stop();
    let deadline = leaf.deadline(TIMEOUT);
    while daemon_status(&leaf)["mesh"]["liveSockets"] != 1 {
        assert!(
            deadline.alive(),
            "the link to the root stayed up: {}",
            daemon_status(&leaf)
        );
        answer_pings(&rt, &mut link);
        leaf.tick_within(&deadline);
    }
    fs::remove_file(&hold).unwrap();
    let wanted = test_b64(renewed.presentation.as_bytes());
    rt.block_on(read_frame(&mut link, |frame| {
        frame["type"] == "presentation" && frame["presentation"] == wanted.as_str()
    }));
}

/// A device shows every peer the credential it holds. One that it receives
/// while it is still opening a link is presented on that link too, although
/// the handshake of the link began with the credential it had before.
#[test]
fn a_link_being_opened_when_a_credential_arrives_is_presented_it() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    let third = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    join_from(&root, &third, "third");
    redeem_member(&root, &third);
    let addr_root = reserve_addr().local_addr().unwrap().to_string();
    configure_mesh(&root, &format!("[mesh]\nlisten = '{addr_root}'\n"));
    let rt = mesh_rt();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let addr_third = listener.local_addr().unwrap();
    configure_mesh(
        &leaf,
        &format!(
            "[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr_root}'\n[[mesh.peers]]\naddress = '{addr_third}'\n"
        ),
    );
    // The leaf dials the third machine, played by the test, while the root is
    // not running: it holds the credential of its invite. The dial is taken
    // and left unanswered.
    leaf.start();
    let (tcp, _) = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(10), listener.accept())
            .await
            .expect("the leaf never dialled its peer")
            .unwrap()
    });
    // The root admits the leaf, which replaces its invite credential.
    root.start();
    wait_member(&leaf);
    let member = ready_mesh(&leaf);

    let mut link = rt.block_on(accept(tcp, local_identity(&third), 0)).unwrap();
    assert_eq!(
        link.admitted.kind,
        CredentialKind::First,
        "the dial was not under way before the admission"
    );
    let frame = rt.block_on(read_frame(&mut link, |frame| {
        frame["type"] == "presentation"
    }));
    assert_eq!(
        frame["presentation"],
        test_b64(member.presentation.as_bytes()),
        "{frame}"
    );
}

// Renaming a device. The root's registry holds a device's name, the device
// carries it in the credential the root issues, and every machine linked to
// the device takes its name from the newest credential it has been shown.

fn sorted(names: &[&str]) -> Vec<String> {
    let mut names: Vec<String> = names.iter().map(|name| name.to_string()).collect();
    names.sort();
    names
}

/// The names `mesh status` lists this machine's peers under, sorted.
fn peer_names(fixture: &Fixture) -> Vec<String> {
    let (ok, stdout, stderr) = run_cli(fixture, &["mesh", "status"]);
    assert!(ok, "mesh status failed: {stderr}");
    let mut names: Vec<String> = stdout
        .lines()
        .skip_while(|line| !line.starts_with("peers:"))
        .skip(1)
        .take_while(|line| line.starts_with("  "))
        .filter_map(|line| line.split_whitespace().next().map(str::to_string))
        .collect();
    names.sort();
    names
}

/// The machines `--machine` can name on `fixture`, sorted: itself and the
/// devices it has a link to. Asking for one that does not exist lists them.
fn known_machines(fixture: &Fixture) -> Vec<String> {
    let (ok, _, stderr) = run_cli(fixture, &["agents", "--machine", "no-such-machine"]);
    assert!(!ok, "a machine named no-such-machine exists");
    listed_machines(&stderr, "known machines: ")
}

/// The session ids `agents --machine <name>` prints, or the error it gave.
fn sessions_on(fixture: &Fixture, name: &str) -> Result<Vec<String>, String> {
    let (ok, stdout, stderr) = run_cli(fixture, &["agents", "--machine", name]);
    if !ok {
        return Err(stderr);
    }
    Ok(stdout
        .lines()
        .map(|line| line.split('\t').next().unwrap_or_default().to_string())
        .collect())
}

/// The machine column `agents` prints for one session.
fn machine_of(fixture: &Fixture, id: &str) -> String {
    let (_, stdout, _) = run_cli(fixture, &["agents"]);
    stdout
        .lines()
        .map(|line| line.split('\t').collect::<Vec<_>>())
        .find(|fields| fields[0] == id)
        .and_then(|fields| fields.get(3).map(|machine| machine.to_string()))
        .unwrap_or_default()
}

/// Step the clock of every daemon in `mesh` until `done` holds.
fn settle(mesh: &[&Fixture], waiting_for: &str, mut done: impl FnMut() -> bool) {
    let deadline = mesh[0].deadline(Duration::from_secs(20));
    while !done() {
        if !deadline.alive() {
            let seen: Vec<String> = mesh
                .iter()
                .map(|fixture| {
                    let listing = fixture.connect().ok(json!({"op":"list","machines":true}));
                    let status = run_cli(fixture, &["mesh", "status"]).1;
                    format!("{status}\nmachines: {}", listing["machines"])
                })
                .collect();
            panic!("{waiting_for}:\n{}", seen.join("\n--\n"));
        }
        for fixture in mesh {
            fixture.tick_within(&deadline);
        }
    }
}

fn advance_clock(fixture: &Fixture, ms: u64) {
    super::common::clock_request(
        &fixture.root.join("manager"),
        json!({"type":"clock_advance","ms":ms}),
    );
}

/// The device names in a root's registry, in registry order.
fn registry_names(root: &Fixture) -> Vec<String> {
    let registry: Value =
        serde_json::from_slice(&fs::read(root.root.join("state/mesh/mesh-registry.json")).unwrap())
            .unwrap();
    registry["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|member| member["name"].as_str().unwrap().to_string())
        .collect()
}

/// `mesh rename <args>` on `fixture`, which must succeed: stdout and stderr.
fn mesh_rename(fixture: &Fixture, args: &[&str]) -> (String, String) {
    let mut command = vec!["mesh", "rename"];
    command.extend(args);
    let (ok, stdout, stderr) = run_cli(fixture, &command);
    assert!(ok, "mesh rename {args:?} failed: {stderr}");
    (stdout.trim().to_string(), stderr)
}

/// A `mesh rename` that must fail without printing a result: its stderr.
fn mesh_rename_refused(fixture: &Fixture, args: &[&str]) -> String {
    let mut command = vec!["mesh", "rename"];
    command.extend(args);
    let (ok, stdout, stderr) = run_cli(fixture, &command);
    assert!(!ok, "mesh rename {args:?} exited 0 (stdout {stdout:?})");
    assert!(stdout.is_empty(), "mesh rename {args:?} printed {stdout:?}");
    stderr
}

/// A root and two members, named as given, each linked to the other two.
fn linked_trio(names: [&str; 3]) -> [Fixture; 3] {
    let mut root = Fixture::new();
    let mut second = Fixture::new();
    let mut third = Fixture::new();
    provision_root(&root, names[0]);
    join_from(&root, &second, names[1]);
    join_from(&root, &third, names[2]);
    let addr_root = reserve_addr().local_addr().unwrap().to_string();
    let addr_second = reserve_addr().local_addr().unwrap().to_string();
    let addr_third = reserve_addr().local_addr().unwrap().to_string();
    configure_mesh(&root, &format!("[mesh]\nlisten = '{addr_root}'\n"));
    configure_mesh(
        &second,
        &format!("[mesh]\nlisten = '{addr_second}'\n[[mesh.peers]]\naddress = '{addr_root}'\n"),
    );
    configure_mesh(
        &third,
        &format!(
            "[mesh]\nlisten = '{addr_third}'\n[[mesh.peers]]\naddress = '{addr_root}'\n[[mesh.peers]]\naddress = '{addr_second}'\n"
        ),
    );
    root.start();
    wait_listening(&root);
    for member in [&mut second, &mut third] {
        member.start();
        wait_member(member);
    }
    let all = sorted(&names);
    settle(
        &[&root, &second, &third],
        "the three machines never linked up",
        || {
            [&root, &second, &third]
                .iter()
                .all(|fixture| known_machines(fixture) == all)
        },
    );
    // A credential only replaces an earlier one: let the root's clock move
    // past the moment it admitted the members.
    root.let_pass(1_000);
    [root, second, third]
}

/// Whether `beta` of an `atlas`, `beta`, `gamma` trio goes by `delta` on all
/// three machines.
fn beta_is_delta(root: &Fixture, beta: &Fixture, gamma: &Fixture) -> bool {
    let machines = sorted(&["atlas", "delta", "gamma"]);
    [root, beta, gamma]
        .iter()
        .all(|fixture| known_machines(fixture) == machines)
        && peer_names(root) == sorted(&["delta", "gamma"])
        && peer_names(gamma) == sorted(&["atlas", "delta"])
        && identity_line(beta).starts_with("delta (member, fp=")
}

#[test]
fn renaming_a_member_changes_its_name_on_every_machine_linked_to_it() {
    let [root, beta, gamma] = linked_trio(["atlas", "beta", "gamma"]);
    let _session = publish(&beta, &root, "beta-session");
    wait_listed_on(&gamma, "pi/beta-session", &[&beta]);
    assert_eq!(agents_on(&root, "beta"), ["pi/beta-session"]);
    let fp = device_fp(&beta);

    let (stdout, stderr) = mesh_rename(&root, &["beta", "delta"]);
    assert_eq!(stdout, format!("renamed {} from beta to delta", &fp[..12]));
    assert!(stderr.is_empty(), "{stderr}");

    let mesh = [&root, &beta, &gamma];
    settle(
        &mesh,
        "a machine kept the former name of the device",
        || beta_is_delta(&root, &beta, &gamma),
    );
    assert_eq!(registry_names(&root), ["atlas", "delta", "gamma"]);
    assert_eq!(machine_of(&beta, "pi/beta-session"), "delta");
    for viewer in [&root, &gamma] {
        settle(
            &mesh,
            "delta never showed the session of the renamed machine",
            || sessions_on(viewer, "delta") == Ok(vec!["pi/beta-session".to_string()]),
        );
        assert_eq!(machine_of(viewer, "pi/beta-session"), "delta");
        let (ok, stdout, stderr) = run_cli(viewer, &["agents", "--machine", "beta"]);
        assert!(
            !ok && stdout.is_empty(),
            "stdout {stdout:?} stderr {stderr}"
        );
        assert!(stderr.contains("no machine named 'beta'"), "{stderr}");
    }
}

/// A root `atlas` and members `beta` and `gamma`, each linked to the other
/// two, with the addresses they listen on. It was beta that dialled gamma.
/// gamma has `recorded` on record for beta from earlier links, lists
/// `configured` in its configuration and has heard of `beacons` on its LAN,
/// and nothing answers at any of them.
fn trio_with_beta_out_of_reach_of_gamma(
    recorded: &[&str],
    configured: &[&str],
    beacons: &[&str],
) -> ([Fixture; 3], [String; 3]) {
    let mut root = Fixture::new();
    let mut beta = Fixture::new();
    let mut gamma = Fixture::new();
    provision_root(&root, "atlas");
    join_from(&root, &beta, "beta");
    join_from(&root, &gamma, "gamma");
    for addr in recorded {
        recorded_for(&gamma, &device_fp(&beta), "beta", addr);
    }
    for addr in beacons {
        seen_on_lan(&gamma, addr);
    }
    let addrs: [String; 3] =
        std::array::from_fn(|_| reserve_addr().local_addr().unwrap().to_string());
    let [addr_root, addr_beta, addr_gamma] = &addrs;
    configure_mesh(&root, &format!("[mesh]\nlisten = '{addr_root}'\n"));
    configure_mesh(
        &beta,
        &format!(
            "[mesh]\nlisten = '{addr_beta}'\n[[mesh.peers]]\naddress = '{addr_root}'\n[[mesh.peers]]\naddress = '{addr_gamma}'\n"
        ),
    );
    let dialled: String = configured
        .iter()
        .map(|addr| format!("[[mesh.peers]]\naddress = '{addr}'\n"))
        .collect();
    configure_mesh(
        &gamma,
        &format!(
            "[mesh]\nlisten = '{addr_gamma}'\n[[mesh.peers]]\naddress = '{addr_root}'\n{dialled}"
        ),
    );
    root.start();
    wait_listening(&root);
    for member in [&mut gamma, &mut beta] {
        member.start();
        wait_member(member);
    }
    let all = sorted(&["atlas", "beta", "gamma"]);
    settle(
        &[&root, &beta, &gamma],
        "the three machines never linked up",
        || {
            [&root, &beta, &gamma]
                .iter()
                .all(|fixture| known_machines(fixture) == all)
        },
    );
    // A credential only replaces an earlier one: let the root's clock move
    // past the moment it admitted the members.
    root.let_pass(1_000);
    ([root, beta, gamma], addrs)
}

/// A machine keeps a row for each address it knows of a device, and `mesh
/// status` lists the device once. A renamed device goes by its new name on
/// every row, whatever the row says of its address, and where it is listed.
#[test]
fn a_renamed_device_goes_by_its_new_name_at_every_address_listed_for_it() {
    const CONFIGURED: &str = "127.0.0.1:2";
    let spare = reserve_addr().local_addr().unwrap().to_string();
    let unanswered = ["127.0.0.1:1", spare.as_str(), CONFIGURED];
    let ([mut root, mut beta, mut gamma], [_, _, addr_gamma]) =
        trio_with_beta_out_of_reach_of_gamma(&unanswered, &[CONFIGURED], &[]);
    let fp = device_fp(&beta);
    // The rows gamma has for beta: those that carry its fingerprint, and the
    // address from the configuration, which has not answered and which the
    // peer book lists for beta.
    let of_beta = |rows: &[Value], field: &str| -> Vec<String> {
        let mut values: Vec<String> = rows
            .iter()
            .filter(|row| row["fingerprint"] == fp.as_str() || row["address"] == CONFIGURED)
            .map(|row| row[field].as_str().unwrap_or_default().to_string())
            .collect();
        values.sort();
        values
    };
    // beta is linked on one of its rows, another stands by for that link,
    // and the configured address is retried.
    let three =
        |rows: &[Value]| of_beta(rows, "state") == ["backoff", "connected-inbound", "standby"];
    let rows = wait_status_rows(
        &gamma,
        "gamma never had three rows for the linked beta",
        three,
    );
    assert_eq!(of_beta(&rows, "name"), ["beta"; 3], "{rows:?}");

    mesh_rename(&root, &["beta", "delta"]);
    let renamed = sorted(&["atlas", "delta", "gamma"]);
    settle(
        &[&root, &beta, &gamma],
        "gamma kept the former name of the device",
        || known_machines(&gamma) == renamed && three(&mesh_status_rows(&gamma)),
    );
    let rows = mesh_status_rows(&gamma);
    assert_eq!(of_beta(&rows, "name"), ["delta"; 3], "{rows:?}");
    let text = mesh_status_text(&gamma);
    let section = peers_section(&text);
    assert_eq!(section[0], "peers:    2 devices, 2 connected", "{text}");
    let shown = |line: &&str| line.split_whitespace().next() == Some("delta");
    assert!(
        section[1..]
            .iter()
            .any(|line| shown(line) && line.contains("connected-inbound")),
        "{text}"
    );
    assert!(!text.contains("beta"), "{text}");

    // gamma's daemon starts anew. Its peer book has the device as it was
    // when gamma last opened a link to it, under its former name, and the
    // device links under the name it has now.
    root.stop();
    gamma.stop();
    fs::remove_file(gamma.root.join("state/mesh/mesh-peers.json")).unwrap();
    for addr in unanswered {
        recorded_for(&gamma, &fp, "beta", addr);
    }
    gamma.start();
    settle(&[&beta, &gamma], "beta never linked to gamma again", || {
        three(&mesh_status_rows(&gamma))
    });
    let rows = mesh_status_rows(&gamma);
    assert_eq!(of_beta(&rows, "name"), ["delta"; 3], "{rows:?}");
    assert!(!mesh_status_text(&gamma).contains("beta"));

    // The device moves to another of the addresses gamma has for it, and no
    // longer dials gamma: its link is now one gamma opened there.
    beta.stop();
    let (ok, _, stderr) = run_cli(&beta, &["mesh", "peers", "rm", &addr_gamma]);
    assert!(ok, "{stderr}");
    configure_mesh(&beta, &format!("[mesh]\nlisten = '{spare}'\n"));
    beta.start();
    let at_spare =
        |row: &Value| row["address"] == spare.as_str() && row["state"] == "connected-outbound";
    settle(
        &[&beta, &gamma],
        "gamma never dialled the address beta moved to",
        || mesh_status_rows(&gamma).iter().any(at_spare),
    );
    let rows = mesh_status_rows(&gamma);
    let names = of_beta(&rows, "name");
    assert!(
        names.len() >= 2 && names.iter().all(|name| name == "delta"),
        "{rows:?}"
    );
    let text = mesh_status_text(&gamma);
    let section = peers_section(&text);
    assert!(
        section[1..]
            .iter()
            .any(|line| shown(line) && line.contains(&spare)),
        "{text}"
    );
    assert!(!text.contains("beta"), "{text}");
}

/// An address a machine heard of on its LAN becomes a row of the device the
/// peer book later records it for. The row takes the name the device goes
/// by now, whatever name came with the address.
#[test]
fn an_address_recorded_for_a_renamed_device_is_listed_under_its_new_name() {
    let heard = reserve_addr().local_addr().unwrap().to_string();
    let ([root, beta, gamma], _) =
        trio_with_beta_out_of_reach_of_gamma(&["127.0.0.1:1"], &[], &[&heard]);
    let fp = device_fp(&beta);
    let rows = mesh_status_rows(&gamma);
    let unidentified = |row: &&Value| row["address"] == heard.as_str() && row["fingerprint"] == "";
    assert_eq!(rows.iter().filter(unidentified).count(), 1, "{rows:?}");

    mesh_rename(&root, &["beta", "delta"]);
    let renamed = sorted(&["atlas", "delta", "gamma"]);
    settle(
        &[&root, &beta, &gamma],
        "gamma kept the former name of the device",
        || known_machines(&gamma) == renamed,
    );
    // A machine that still has the device under its former name passes the
    // address on as one of that device's.
    recorded_for(&gamma, &fp, "beta", &heard);
    manager_conn(&gamma).request_ok(json!({"type":"messaging_reconnect"}));
    let rows = wait_status_rows(
        &gamma,
        "the address never became a row of the device",
        |rows| {
            rows.iter()
                .any(|row| row["address"] == heard.as_str() && row["fingerprint"] == fp.as_str())
        },
    );
    let named: Vec<&Value> = rows
        .iter()
        .filter(|row| row["fingerprint"] == fp.as_str())
        .collect();
    assert!(
        named.len() >= 2 && named.iter().all(|row| row["name"] == "delta"),
        "{rows:?}"
    );
    let text = mesh_status_text(&gamma);
    assert!(
        unnamed_rows(&text).is_empty() && !text.contains("beta"),
        "{text}"
    );
}

#[test]
fn a_rename_survives_daemon_restarts_and_a_renewal() {
    let [mut root, mut beta, gamma] = linked_trio(["atlas", "beta", "gamma"]);
    mesh_rename(&root, &["beta", "delta"]);
    settle(
        &[&root, &beta, &gamma],
        "the rename never took effect",
        || beta_is_delta(&root, &beta, &gamma),
    );

    beta.stop();
    root.stop();
    root.start();
    beta.start();
    settle(
        &[&root, &beta, &gamma],
        "the new name did not survive the restarts",
        || beta_is_delta(&root, &beta, &gamma),
    );

    // Past the half-life of every credential: the root renews them. Its
    // clock moves last, so that no credential reaches a machine too early.
    let before = ready_mesh(&beta).not_after;
    for fixture in [&beta, &gamma, &root] {
        advance_clock(fixture, 4 * 86_400_000);
    }
    settle(
        &[&root, &beta, &gamma],
        "the renewal never reached the renamed device",
        || ready_mesh(&beta).not_after > before,
    );
    assert_eq!(ready_mesh(&beta).name, "delta");
    settle(
        &[&root, &beta, &gamma],
        "the new name did not survive the renewal",
        || beta_is_delta(&root, &beta, &gamma),
    );
}

#[test]
fn a_member_renamed_while_offline_takes_the_new_name_when_it_returns() {
    let [root, mut beta, gamma] = linked_trio(["atlas", "beta", "gamma"]);
    beta.stop();
    mesh_rename(&root, &["beta", "delta"]);
    // The third machine has the address of the device and goes on calling
    // it by the name it knows while it is away.
    settle(
        &[&root, &gamma],
        "the root and the third machine never linked up again",
        || {
            known_machines(&root) == sorted(&["atlas", "gamma"])
                && known_machines(&gamma) == sorted(&["atlas", "beta", "gamma"])
        },
    );
    beta.start();
    settle(
        &[&root, &beta, &gamma],
        "the returning device never took its new name",
        || beta_is_delta(&root, &beta, &gamma),
    );
}

/// A root `atlas` and members `hub` and `leaf`. The hub is linked to both
/// of the others, and the leaf to the hub alone.
fn root_hub_and_leaf() -> [Fixture; 3] {
    let mut root = Fixture::new();
    let mut hub = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "atlas");
    join_from(&root, &hub, "hub");
    join_from(&root, &leaf, "leaf");
    let addr_root = reserve_addr().local_addr().unwrap().to_string();
    let addr_hub = reserve_addr().local_addr().unwrap().to_string();
    configure_mesh(&root, &format!("[mesh]\nlisten = '{addr_root}'\n"));
    configure_mesh(
        &hub,
        &format!("[mesh]\nlisten = '{addr_hub}'\n[[mesh.peers]]\naddress = '{addr_root}'\n"),
    );
    // The leaf listens nowhere: it is linked only to the machines it dials.
    // It reaches the root once, to be admitted, and then forgets the address.
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = ''\n[[mesh.peers]]\naddress = '{addr_root}'\n"),
    );
    root.start();
    wait_listening(&root);
    hub.start();
    wait_member(&hub);
    leaf.start();
    wait_member(&leaf);
    leaf.stop();
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = ''\n[[mesh.peers]]\naddress = '{addr_hub}'\n"),
    );
    let (ok, _, stderr) = run_cli(&leaf, &["mesh", "peers", "rm", &addr_root]);
    assert!(ok, "{stderr}");
    leaf.start();
    settle(
        &[&root, &hub, &leaf],
        "the leaf never linked to the hub alone",
        || {
            known_machines(&root) == sorted(&["atlas", "hub"])
                && known_machines(&hub) == sorted(&["atlas", "hub", "leaf"])
                && known_machines(&leaf) == sorted(&["hub", "leaf"])
        },
    );
    root.let_pass(1_000);
    [root, hub, leaf]
}

#[test]
fn a_member_with_no_link_to_the_root_is_renamed_through_another_member() {
    let [root, hub, leaf] = root_hub_and_leaf();
    let mesh = [&root, &hub, &leaf];
    let before = handshakes(&mesh);

    mesh_rename(&root, &["leaf", "twig"]);
    // The root reads its registry again within a moment, keeps its link to
    // the hub and issues the leaf a credential under its new name at once,
    // not in the renewal round that comes once a minute. It has no link to
    // the leaf: it sends the credential to the hub, which passes it on, and
    // the leaf shows it to the hub.
    within(
        &mesh,
        5_000,
        "the new name never reached the leaf through the hub",
        || {
            known_machines(&root) == sorted(&["atlas", "hub"])
                && known_machines(&hub) == sorted(&["atlas", "hub", "twig"])
                && known_machines(&leaf) == sorted(&["hub", "twig"])
                && identity_line(&leaf).starts_with("twig (member, fp=")
                && peer_names(&hub) == sorted(&["atlas", "twig"])
        },
    );
    assert_eq!(
        handshakes(&mesh),
        before,
        "a link was opened again for the rename"
    );
}

#[test]
fn the_root_renames_itself() {
    let [mut root, beta, gamma] = linked_trio(["atlas", "beta", "gamma"]);
    let _session = publish(&root, &beta, "atlas-session");
    let fp = device_fp(&root);

    let (stdout, _) = mesh_rename(&root, &["omega"]);
    assert_eq!(stdout, format!("renamed {} from atlas to omega", &fp[..12]));

    let renamed = |root: &Fixture| {
        let machines = sorted(&["beta", "gamma", "omega"]);
        [root, &beta, &gamma]
            .iter()
            .all(|fixture| known_machines(fixture) == machines)
            && peer_names(&beta) == sorted(&["gamma", "omega"])
            && peer_names(&gamma) == sorted(&["beta", "omega"])
            && identity_line(root).starts_with("omega (root, fp=")
    };
    settle(
        &[&root, &beta, &gamma],
        "the root never went by omega",
        || renamed(&root),
    );
    settle(
        &[&root, &beta, &gamma],
        "omega never showed the session of the root",
        || sessions_on(&beta, "omega") == Ok(vec!["pi/atlas-session".to_string()]),
    );
    let (ok, stdout, stderr) = run_cli(&beta, &["agents", "--machine", "atlas"]);
    assert!(
        !ok && stdout.is_empty(),
        "stdout {stdout:?} stderr {stderr}"
    );
    assert!(stderr.contains("no machine named 'atlas'"), "{stderr}");
    assert_eq!(agents_on(&root, "omega"), ["pi/atlas-session"]);
    assert_eq!(machine_of(&root, "pi/atlas-session"), "omega");
    assert_eq!(registry_names(&root), ["omega", "beta", "gamma"]);

    root.stop();
    root.start();
    settle(
        &[&root, &beta, &gamma],
        "the root lost its new name in a restart",
        || renamed(&root),
    );
}

#[test]
fn renaming_one_of_two_devices_that_share_a_name_changes_both_labels() {
    let mut root = Fixture::new();
    let mut first = Fixture::new();
    let mut second = Fixture::new();
    provision_root(&root, "atlas");
    join_from(&root, &first, "box");
    join_from(&root, &second, "box");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let addr = wait_listening(&root);
    for member in [&mut first, &mut second] {
        configure_mesh(
            member,
            &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
        );
        member.start();
        wait_member(member);
    }
    let _first = publish(&first, &root, "first-session");
    let _second = publish(&second, &root, "second-session");
    let (fp_first, fp_second) = (device_fp(&first), device_fp(&second));
    let shared = [
        format!("box#{}", &fp_first[..8]),
        format!("box#{}", &fp_second[..8]),
    ];
    let mesh = [&root, &first, &second];
    let labels = |root: &Fixture| {
        [
            machine_of(root, "pi/first-session"),
            machine_of(root, "pi/second-session"),
        ]
    };
    settle(
        &mesh,
        "the two devices never got their fingerprint labels",
        || labels(&root) == shared,
    );
    root.let_pass(1_000);

    // The name the two share does not say which device is meant.
    let stderr = mesh_rename_refused(&root, &["box", "crate"]);
    assert!(stderr.contains("ambiguous device \"box\""), "{stderr}");
    let mut candidates = [
        format!("box ({})", &fp_first[..12]),
        format!("box ({})", &fp_second[..12]),
    ];
    candidates.sort();
    assert_eq!(
        listed_machines(&stderr, "candidates: "),
        candidates,
        "{stderr}"
    );
    assert_eq!(registry_names(&root), ["atlas", "box", "box"]);

    let (stdout, stderr) = mesh_rename(&root, &[&fp_first[..12], "crate"]);
    assert_eq!(
        stdout,
        format!("renamed {} from box to crate", &fp_first[..12])
    );
    assert!(stderr.is_empty(), "{stderr}");
    settle(
        &mesh,
        "the two devices kept their fingerprint labels",
        || labels(&root) == ["crate".to_string(), "box".to_string()],
    );

    // A name another device has is accepted, as it is when a device joins.
    root.let_pass(1_000);
    let (_, stderr) = mesh_rename(&root, &["crate", "box"]);
    assert!(
        stderr.contains("another device is also named box"),
        "{stderr}"
    );
    settle(
        &mesh,
        "the two devices never got their fingerprint labels back",
        || labels(&root) == shared,
    );

    // Named like the root, the device carries no suffix there: the root is
    // linked to one device of that name, and the name selects it.
    root.let_pass(1_000);
    let (_, stderr) = mesh_rename(&root, &[&fp_first[..12], "atlas"]);
    assert!(
        stderr.contains("another device is also named atlas"),
        "{stderr}"
    );
    settle(
        &mesh,
        "the device never went by the name of the root",
        || {
            machine_of(&root, "pi/first-session") == "atlas"
                && sessions_on(&root, "atlas") == Ok(vec!["pi/first-session".to_string()])
        },
    );
}

/// A device whose dial the tie-break refuses keeps the link it has. The
/// credential of the refused dial may be older than the one it has shown on
/// that link, and does not bring back the name it carried.
#[test]
fn a_refused_dial_does_not_bring_back_a_former_name() {
    let mut root = Fixture::new();
    provision_root(&root, "atlas");
    // The root's key sorts first: it keeps its own dial and refuses the leaf's.
    let leaf = member_ordered(&root, true);
    let rt = mesh_rt();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let addr_leaf = listener.local_addr().unwrap();
    let addr = reserve_addr().local_addr().unwrap().to_string();
    configure_mesh(
        &root,
        &format!("[mesh]\nlisten = '{addr}'\n[[mesh.peers]]\naddress = '{addr_leaf}'\n"),
    );
    root.start();
    wait_listening(&root);
    let former = local_identity(&leaf);
    let mut link = accept_dial(&rt, &listener, &leaf);
    settle(&[&root], "the root never linked to the leaf", || {
        peer_names(&root) == ["leaf"]
    });
    root.let_pass(1_000);

    // The root reads its registry again and issues the leaf, played by the
    // test, a credential under its new name on the link it has. The root
    // goes by its registry from then on, although the leaf keeps to the
    // credential it presented.
    mesh_rename(&root, &[&device_fp(&leaf)[..12], "twig"]);
    root.let_pass(500);
    rt.block_on(read_frame(&mut link, |frame| frame["type"] == "credential"));
    let renamed =
        || peer_names(&root) == ["twig"] && known_machines(&root) == sorted(&["atlas", "twig"]);
    settle(
        &[&root],
        "the root kept the former name of the leaf",
        renamed,
    );

    let mut refused = dial_on(&rt, former, &addr, 0).unwrap();
    assert!(
        open_and_quiet(&rt, &mut refused),
        "the refused dial was not kept"
    );
    root.let_pass(500);
    assert!(
        renamed(),
        "{:?} {:?}",
        peer_names(&root),
        known_machines(&root)
    );
    assert!(open_and_quiet(&rt, &mut link), "the link in use was closed");
}

/// The longest name there can be goes through every step a name takes: the
/// registry, the credential, the hello of a handshake and the labels.
#[test]
fn the_longest_name_survives_a_rename_and_a_reconnect() {
    let [root, mut beta, gamma] = linked_trio(["atlas", "beta", "gamma"]);
    // Every byte of it is one that JSON writes as two, which makes the
    // largest hello a name can make.
    let longest = "\"".repeat(255);
    // A machine shows the first 64 characters of a name.
    let shown = "\"".repeat(64);
    mesh_rename(&root, &["beta", longest.as_str()]);
    let renamed = |beta: &Fixture| {
        let machines = sorted(&["atlas", "gamma", shown.as_str()]);
        [&root, beta, &gamma]
            .iter()
            .all(|fixture| known_machines(fixture) == machines)
            && peer_names(&root) == sorted(&["gamma", shown.as_str()])
            && peer_names(&gamma) == sorted(&["atlas", shown.as_str()])
            && ready_mesh(beta).name == longest
    };
    settle(
        &[&root, &beta, &gamma],
        "the longest name never took effect",
        || renamed(&beta),
    );
    assert_eq!(registry_names(&root), ["atlas", longest.as_str(), "gamma"]);

    // Every link of the device is opened anew, under the name.
    beta.stop();
    beta.start();
    settle(
        &[&root, &beta, &gamma],
        "the device did not come back under the longest name",
        || renamed(&beta),
    );
}

/// A renamed device still holds the credential it had before, and that one
/// is valid until it expires. A machine that holds the later credential goes
/// by it, whichever of the two the device presents.
#[test]
fn an_earlier_credential_does_not_bring_back_a_former_name() {
    use pi_famulus::intercom::mesh::identity::RootAuthority;
    let mut root = Fixture::new();
    let mut gamma = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "atlas");
    join_from(&root, &gamma, "gamma");
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    // A renewal from before the rename: later than the credential the leaf
    // holds, and under its former name as well.
    let renewal = RootAuthority::load(&root.root.join("state/mesh"))
        .unwrap()
        .issue_for(ready_mesh(&leaf).device.spki(), 1, 7 * 86_400_000)
        .unwrap();
    let addr_root = reserve_addr().local_addr().unwrap().to_string();
    let addr_gamma = reserve_addr().local_addr().unwrap().to_string();
    configure_mesh(&root, &format!("[mesh]\nlisten = '{addr_root}'\n"));
    configure_mesh(
        &gamma,
        &format!("[mesh]\nlisten = '{addr_gamma}'\n[[mesh.peers]]\naddress = '{addr_root}'\n"),
    );
    root.start();
    wait_listening(&root);
    gamma.start();
    wait_member(&gamma);
    let mesh = [&root, &gamma];

    // The leaf, played by the test, is linked to the third machine.
    let rt = mesh_rt();
    let former = local_identity(&leaf);
    let mut first = dial_on(&rt, former.clone(), &addr_gamma, 0).unwrap();
    settle(&mesh, "the third machine never linked to the leaf", || {
        peer_names(&gamma) == sorted(&["atlas", "leaf"])
    });
    root.let_pass(1_000);

    mesh_rename(&root, &["leaf", "twig"]);
    root.let_pass(500);
    settle(
        &mesh,
        "the root and the third machine never linked up again",
        || {
            known_machines(&root).contains(&"gamma".to_string())
                && known_machines(&gamma).contains(&"atlas".to_string())
        },
    );
    for fixture in mesh {
        fixture.let_pass(DRAIN_GRACE_MS + 1_000);
    }
    // The leaf reaches the root under the credential it holds and is issued
    // one under its new name, which the root passes on to the third machine.
    let mut to_root = dial_on(&rt, former.clone(), &addr_root, 0).unwrap();
    let issued = rt.block_on(read_frame(&mut to_root, |frame| {
        frame["type"] == "credential"
    }));
    rt.block_on(read_frame(&mut first, |frame| {
        frame["type"] == "credential_bundle"
            && frame["credentials"]
                .as_array()
                .is_some_and(|held| held.contains(&issued["credential"]))
    }));
    let renamed = || {
        peer_names(&gamma) == sorted(&["atlas", "twig"])
            && known_machines(&gamma) == sorted(&["atlas", "gamma", "twig"])
    };
    // The third machine was linked to the leaf, under the credential the
    // leaf holds, before the later one reached it. It had taken that one in
    // by the time it passed it on, and has gone by it since.
    assert!(
        renamed(),
        "{:?} {:?}",
        peer_names(&gamma),
        known_machines(&gamma)
    );

    // The leaf keeps to the credential it held, and opens a new link under
    // it. The third machine has named the link by the time it starts its
    // session on it.
    let mut again = dial_on(&rt, former, &addr_gamma, 0).unwrap();
    rt.block_on(read_frame(&mut again, |frame| frame["type"] == "snapshot"));
    assert!(
        renamed(),
        "{:?} {:?}",
        peer_names(&gamma),
        known_machines(&gamma)
    );

    // Nor does a credential that is later than that one and earlier than the
    // rename.
    let presentation =
        json!({"type":"presentation","v":1,"presentation":test_b64(renewal.as_bytes())});
    send_and_wait(&rt, &mut again, &presentation);
    assert!(
        renamed(),
        "{:?} {:?}",
        peer_names(&gamma),
        known_machines(&gamma)
    );
    assert!(open_and_quiet(&rt, &mut again), "the link was closed");
}

/// The root is the authority on names and goes by its registry, also for a
/// device that holds a credential which outlasts the one issued under its
/// new name, as it can when the root's clock was set back in between.
#[test]
fn the_root_names_a_device_as_its_registry_does() {
    use pi_famulus::intercom::mesh::identity::{install_own_member, RootAuthority};
    let mut root = Fixture::new();
    provision_root(&root, "atlas");
    let leaf = Fixture::new();
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    // The leaf holds a credential that expires after any the root issues
    // from now on, and there is one that expires later still.
    let held = ready_mesh(&leaf);
    let spki = held.device.spki();
    let mut authority = RootAuthority::load(&root.root.join("state/mesh")).unwrap();
    let lasting = authority.issue_for(spki, 1, 30 * 86_400_000).unwrap();
    let longer = authority.issue_for(spki, 1, 31 * 86_400_000).unwrap();
    install_own_member(
        &held.dir,
        &held.root_spki,
        spki,
        lasting.as_bytes(),
        1,
        held.not_after,
    )
    .unwrap();
    let rt = mesh_rt();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let addr_leaf = listener.local_addr().unwrap();
    configure_mesh(
        &root,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr_leaf}'\n"),
    );
    root.start();
    let listening = wait_listening(&root);
    let mut first = accept_dial(&rt, &listener, &leaf);
    settle(&[&root], "the root never linked to the leaf", || {
        peer_names(&root) == ["leaf"]
    });
    root.let_pass(1_000);

    mesh_rename(&root, &["leaf", "twig"]);
    root.let_pass(500);
    let renamed =
        || peer_names(&root) == ["twig"] && known_machines(&root) == sorted(&["atlas", "twig"]);
    // The root keeps the link it has and issues the leaf a credential on
    // it. The leaf, played by the test, keeps to the one it holds and
    // closes the link, once the root's clock has moved on: a credential the
    // root issues later is then a later one. The root dials anew, and the
    // leaf presents the credential it holds. The root starts its session
    // under the new name.
    rt.block_on(read_frame(&mut first, |frame| {
        frame["type"] == "credential"
    }));
    root.let_pass(250);
    drop(first);
    let mut link = accept_next_dial(&rt, &listener, &leaf, &root);
    assert_eq!(link.admitted.peer_name, "atlas");
    rt.block_on(read_frame(&mut link, |frame| frame["type"] == "snapshot"));
    assert!(
        renamed(),
        "{:?} {:?}",
        peer_names(&root),
        known_machines(&root)
    );
    // It issues the leaf a credential under that name, which expires before
    // the one the leaf holds, and passes it on.
    let issued = rt.block_on(read_frame(&mut link, |frame| frame["type"] == "credential"));
    rt.block_on(read_frame(&mut link, |frame| {
        frame["type"] == "credential_bundle"
            && frame["credentials"]
                .as_array()
                .is_some_and(|held| held.contains(&issued["credential"]))
    }));
    assert!(
        renamed(),
        "{:?} {:?}",
        peer_names(&root),
        known_machines(&root)
    );
    // Nor does it take a name from a credential that a machine passes on to
    // it, or that the device presents on the link.
    let longer = test_b64(longer.as_bytes());
    for frame in [
        json!({"type":"credential_bundle","v":1,"credentials":[longer]}),
        json!({"type":"presentation","v":1,"presentation":longer}),
    ] {
        send_and_wait(&rt, &mut link, &frame);
        let sent = &frame["type"];
        assert!(
            renamed(),
            "{sent} {:?} {:?}",
            peer_names(&root),
            known_machines(&root)
        );
    }
    // The root dialled anew because its link was closed, and for nothing
    // else: its mesh, and so its listener, are the ones it started with.
    assert_eq!(
        wait_listening(&root),
        listening,
        "the root started its mesh anew"
    );
}

#[test]
fn a_rename_onto_a_name_in_use_says_how_the_two_are_told_apart() {
    let root = Fixture::new();
    let first = Fixture::new();
    let second = Fixture::new();
    provision_root(&root, "atlas");
    for (member, name) in [(&first, "box"), (&second, "crate")] {
        join_from(&root, member, name);
        redeem_member(&root, member);
    }
    let fp = device_fp(&second);
    // The same name: only a machine linked to both has two devices of it.
    let (_, stderr) = mesh_rename(&root, &["crate", "box"]);
    assert_eq!(
        stderr.trim_end(),
        "note: another device is also named box; a machine linked to both shows each as \
         box#<first 8 characters of its fingerprint>, and on either of the two `--machine box` \
         selects the other"
    );
    // A name that `--machine` takes for the same one.
    for name in ["Box", "box.local", "BOX.LOCAL"] {
        let (_, stderr) = mesh_rename(&root, &[&fp[..12], name]);
        assert_eq!(
            stderr.trim_end(),
            "note: another device is named box; `--machine` ignores case and one trailing \
             .local, so only the exact spelling tells the two apart",
            "{name}"
        );
    }
    // The root is a device like the others.
    let (_, stderr) = mesh_rename(&root, &[&fp[..12], "Atlas.local"]);
    assert!(
        stderr.starts_with("note: another device is named atlas; "),
        "{stderr}"
    );
    let (_, stderr) = mesh_rename(&root, &[&fp[..12], "crate"]);
    assert!(stderr.is_empty(), "{stderr}");
}

#[test]
fn rename_prints_stored_names_without_their_control_characters() {
    let root = Fixture::new();
    let member = Fixture::new();
    provision_root(&root, "atlas");
    // The member knows the root's device from its invite.
    fs::create_dir_all(member.root.join("state")).unwrap();
    let token = invite_with_options(
        &mesh_home(&root),
        Some("1h"),
        Some("127.0.0.1:7447"),
        true,
        false,
        0,
    )
    .unwrap()
    .stdout;
    join(&mesh_home(&member), &token, Some("beta"), 0).unwrap();
    redeem_member(&root, &member);
    let fp = device_fp(&member);
    let one_clean_line = |text: &str| {
        assert!(
            !text.contains('\u{1b}'),
            "an escape sequence reached the terminal: {text:?}"
        );
        assert_eq!(text.trim_end().lines().count(), 1, "{text:?}");
    };
    let shown = "ghost[1A[2Kpi-famulus: nothing fits";

    store_registry_name(&root, "beta", FORGING_NAME);
    let (stdout, stderr) = mesh_rename(&root, &[&fp[..12], "tidy"]);
    one_clean_line(&stdout);
    assert_eq!(
        stdout,
        format!("renamed {} from {shown} to tidy", &fp[..12])
    );
    assert!(stderr.is_empty(), "{stderr}");

    store_registry_name(&root, "tidy", FORGING_NAME);
    let (ok, _, stderr) = run_cli(&root, &["mesh", "revoke", &fp[..12]]);
    assert!(ok, "{stderr}");
    let stderr = mesh_rename_refused(&root, &[&fp[..12], "tidy"]);
    one_clean_line(&stderr);
    let refusal = format!("device {} ({shown}) is revoked", &fp[..12]);
    assert!(stderr.contains(&refusal), "{stderr:?}");

    // A member names the device that invited it from its own records.
    let book = member.root.join("state/mesh/mesh-peers.json");
    let mut recorded: Value = serde_json::from_slice(&fs::read(&book).unwrap()).unwrap();
    recorded["peers"][0]["name"] = json!(FORGING_NAME);
    fs::write(&book, serde_json::to_vec(&recorded).unwrap()).unwrap();
    let stderr = mesh_rename_refused(&member, &["delta"]);
    one_clean_line(&stderr);
    assert!(
        stderr.contains(&format!("({shown}, which invited this machine)")),
        "{stderr:?}"
    );
}

/// The words a POSIX shell makes of `arguments`.
fn shell_words(arguments: &str) -> Vec<String> {
    let output = common::command("sh")
        .arg("-c")
        .arg(format!("printf '%s\\n' {arguments}"))
        .output()
        .unwrap();
    assert!(output.status.success(), "sh did not take {arguments:?}");
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn a_member_is_told_to_rename_on_the_root() {
    let root = Fixture::new();
    let member = Fixture::new();
    let stranger = Fixture::new();
    provision_root(&root, "atlas");
    // An invite that carries the root's address names the root's device.
    fs::create_dir_all(member.root.join("state")).unwrap();
    let token = invite_with_options(
        &mesh_home(&root),
        Some("1h"),
        Some("127.0.0.1:7447"),
        true,
        false,
        0,
    )
    .unwrap()
    .stdout;
    join(&mesh_home(&member), &token, Some("beta"), 0).unwrap();
    join_from(&root, &stranger, "gamma");
    let fp = device_fp(&member);

    let own = format!("pi-famulus mesh rename {} delta", &fp[..12]);
    for (args, command) in [
        (&["delta"][..], own.as_str()),
        (&["beta", "delta"][..], "pi-famulus mesh rename beta delta"),
    ] {
        let stderr = mesh_rename_refused(&member, args);
        let expected = format!(
            "this machine is not the mesh root; run this on the root machine (atlas, which invited this machine): {command}"
        );
        assert!(stderr.contains(&expected), "{args:?}: {stderr}");
    }
    // An invite without an address does not say which device the root is.
    let stderr = mesh_rename_refused(&stranger, &["delta"]);
    let expected = format!(
        "this machine is not the mesh root; run this on the root machine: pi-famulus mesh rename {} delta",
        &device_fp(&stranger)[..12]
    );
    assert!(stderr.contains(&expected), "{stderr}");
    assert_eq!(ready_mesh(&member).name, "beta");
    // Each argument is printed whole, as one word of a POSIX shell, and
    // after `--` when one of them begins like an option.
    let long = "w".repeat(100);
    let printed_for = |args: &[&str]| {
        let stderr = mesh_rename_refused(&member, args);
        let printed = stderr.trim_end().split_once("pi-famulus mesh rename ");
        shell_words(
            printed
                .unwrap_or_else(|| panic!("no command in {stderr}"))
                .1,
        )
    };
    assert_eq!(
        printed_for(&["old laptop", "it's new"]),
        ["old laptop", "it's new"]
    );
    assert_eq!(printed_for(&["it's new"]), [&fp[..12], "it's new"]);
    assert_eq!(printed_for(&["beta", &long]), ["beta", long.as_str()]);
    assert_eq!(printed_for(&["--", "-x"]), ["--", &fp[..12], "-x"]);
    let dashed = printed_for(&["--", "beta", "-x"]);
    assert_eq!(dashed, ["--", "beta", "-x"]);

    // The commands a member is given work on the root as they are printed.
    redeem_member(&root, &member);
    let dashed: Vec<&str> = dashed.iter().map(String::as_str).collect();
    let (stdout, _) = mesh_rename(&root, &dashed);
    assert_eq!(stdout, format!("renamed {} from beta to -x", &fp[..12]));
    let (stdout, _) = mesh_rename(&root, &[&fp[..12], "delta"]);
    assert_eq!(stdout, format!("renamed {} from -x to delta", &fp[..12]));
    assert_eq!(registry_names(&root), ["atlas", "delta"]);
}

#[test]
fn rename_refusals_leave_the_registry_as_it_was() {
    let outsider = Fixture::new();
    let stderr = mesh_rename_refused(&outsider, &["delta"]);
    assert!(stderr.contains("not in a mesh"), "{stderr}");

    let root = Fixture::new();
    let beta = Fixture::new();
    let lower = Fixture::new();
    let upper = Fixture::new();
    provision_root(&root, "atlas");
    for (member, name) in [(&beta, "beta"), (&lower, "twin"), (&upper, "Twin")] {
        join_from(&root, member, name);
        redeem_member(&root, member);
    }
    let names = ["atlas", "beta", "twin", "Twin"];
    assert_eq!(registry_names(&root), names);
    let fp = device_fp(&beta);
    let absent = "0".repeat(64);
    let cases: [(&[&str], String); 6] = [
        (&["nosuch", "delta"], "unknown device \"nosuch\"".into()),
        (
            &[absent.as_str(), "delta"],
            format!("unknown device \"{absent}\""),
        ),
        (
            &["beta", "beta"],
            format!("device {} is already named beta", &fp[..12]),
        ),
        (
            &["atlas"],
            format!("device {} is already named atlas", &device_fp(&root)[..12]),
        ),
        (&["beta", ""], "device name must not be empty".into()),
        (&[""], "device name must not be empty".into()),
    ];
    for (args, expected) in cases {
        let stderr = mesh_rename_refused(&root, args);
        assert!(stderr.contains(&expected), "{args:?}: {stderr}");
        assert_eq!(registry_names(&root), names, "{args:?}");
    }
    for (name, refusal) in unusable_names() {
        for args in [vec!["beta", name.as_str()], vec![name.as_str()]] {
            let stderr = mesh_rename_refused(&root, &args);
            assert!(stderr.contains(refusal), "{args:?}: {stderr}");
            assert_eq!(registry_names(&root), names, "{args:?}");
        }
    }

    // A name is matched without regard to case, so `twin` is two devices.
    let stderr = mesh_rename_refused(&root, &["twin", "delta"]);
    assert!(stderr.contains("ambiguous device \"twin\""), "{stderr}");
    let mut candidates = [
        format!("twin ({})", &device_fp(&lower)[..12]),
        format!("Twin ({})", &device_fp(&upper)[..12]),
    ];
    candidates.sort();
    assert_eq!(
        listed_machines(&stderr, "candidates: "),
        candidates,
        "{stderr}"
    );
    assert_eq!(registry_names(&root), names);

    let (ok, _, stderr) = run_cli(&root, &["mesh", "revoke", "beta"]);
    assert!(ok, "{stderr}");
    let stderr = mesh_rename_refused(&root, &["beta", "delta"]);
    let expected = format!("device {} (beta) is revoked", &fp[..12]);
    assert!(stderr.contains(&expected), "{stderr}");
    assert_eq!(registry_names(&root), names);
}

/// The root dials a member that was renamed while it was away for longer
/// than its credential lasts. The dial renews the member and leaves no
/// link, and the root lists the address under the name in its registry.
#[test]
fn the_root_names_a_member_it_renews_over_a_dial_as_its_registry_does() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "atlas");
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    mesh_rename(&root, &["leaf", "twig"]);
    // Both machines start after the member's seven days are over.
    let late = (7 * 86_400_000u64 + 5 * 60_000 + 2_000).to_string();
    let late = [("PI_FAMULUS_TEST_CLOCK_START_MS", late.as_str())];
    configure_mesh(&leaf, "[mesh]\nlisten = '127.0.0.1:0'\n");
    leaf.start_with(&[], &late);
    let addr = wait_listening(&leaf);
    configure_mesh(
        &root,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    root.start_with(&[], &late);
    let (row, line) = settled_row(&root, &addr);
    assert!(
        row["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("was renewed over this dial"),
        "{row}"
    );
    assert_eq!(row["name"], "twig", "{row}");
    assert_eq!(line.split_whitespace().next(), Some("twig"), "{line}");
}

/// The daemon of the root writes its registry itself when it admits a
/// device or renews one. A rename that the CLI makes while such a write is
/// under way shows on the root without the renamed device reconnecting.
#[test]
fn a_rename_made_during_a_registry_write_of_the_daemon_shows_on_the_root() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    let late = Fixture::new();
    provision_root(&root, "atlas");
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    join_from(&root, &late, "late");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    let hold = root.root.join("hold-registry-write");
    let held = root.root.join("hold-registry-write.held");
    root.start_with(
        &[],
        &[(
            "PI_FAMULUS_MESH_HOLD_REGISTRY_WRITE",
            &hold.to_string_lossy(),
        )],
    );
    let addr = wait_listening(&root);
    let rt = mesh_rt();
    // The leaf, played by the test, is linked to the root.
    let mut link = dial_on(&rt, local_identity(&leaf), &addr, 0).unwrap();
    rt.block_on(read_frame(&mut link, |frame| frame["type"] == "snapshot"));
    assert_eq!(peer_names(&root), ["leaf"]);

    // A second device redeems its invite. The daemon has read the state of
    // its mesh directory and is about to write the registry.
    fs::write(&hold, b"").unwrap();
    let mut joining = dial_on(&rt, local_identity(&late), &addr, 0).unwrap();
    let deadline = Instant::now() + TIMEOUT;
    while !held.exists() {
        assert!(
            Instant::now() < deadline,
            "the daemon never began its registry write"
        );
        thread::sleep(Duration::from_millis(10));
    }
    mesh_rename(&root, &["leaf", "twig"]);
    fs::remove_file(&hold).unwrap();
    rt.block_on(read_frame(&mut joining, |frame| {
        frame["type"] == "credential"
    }));

    // The daemon takes what the registry holds now for its own write, and
    // does not open its links again.
    root.let_pass(1_000);
    assert_eq!(peer_names(&root), ["late", "twig"]);
    assert_eq!(known_machines(&root), sorted(&["atlas", "late", "twig"]));
    // It issues the leaf a credential under the new name on the link the
    // leaf has, in a renewal round it starts for the rename: the round that
    // comes once a minute is not due yet.
    let issued = rt.block_on(read_frame(&mut link, |frame| frame["type"] == "credential"));
    let on_record = load_issued(&root.root.join("state/mesh"));
    let on_record = on_record
        .get(&device_fp(&leaf))
        .expect("the root has no credential on record for the leaf");
    assert_eq!(issued["credential"], test_b64(on_record), "{issued}");
    let names = pi_famulus::intercom::mesh::identity::verify_member_anywhere(
        &ready_mesh(&root).root_spki,
        on_record,
        0,
    );
    assert_eq!(names.unwrap().name, "twig");
    // The leaf is still on the connection it had.
    send_and_wait(
        &rt,
        &mut link,
        &json!({"type":"credential_bundle","v":1,"credentials":[]}),
    );
}

/// The same for a rename of the root itself: it has no link and no row to
/// go by another name on, and runs under the name in its credential.
#[test]
fn a_rename_of_the_root_during_a_registry_write_takes_effect_at_once() {
    let mut root = Fixture::new();
    let late = Fixture::new();
    provision_root(&root, "atlas");
    join_from(&root, &late, "late");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    let hold = root.root.join("hold-registry-write");
    let held = root.root.join("hold-registry-write.held");
    root.start_with(
        &[],
        &[(
            "PI_FAMULUS_MESH_HOLD_REGISTRY_WRITE",
            &hold.to_string_lossy(),
        )],
    );
    let addr = wait_listening(&root);
    // A credential only replaces an earlier one: let the root's clock move
    // past the moment its own was made.
    root.let_pass(1_000);

    // A device redeems its invite. The daemon has read the state of its
    // mesh directory and is about to write the registry.
    let rt = mesh_rt();
    fs::write(&hold, b"").unwrap();
    let mut joining = dial_on(&rt, local_identity(&late), &addr, 0).unwrap();
    let deadline = Instant::now() + TIMEOUT;
    while !held.exists() {
        assert!(
            Instant::now() < deadline,
            "the daemon never began its registry write"
        );
        thread::sleep(Duration::from_millis(10));
    }
    mesh_rename(&root, &["omega"]);
    fs::remove_file(&hold).unwrap();
    rt.block_on(read_frame(&mut joining, |frame| {
        frame["type"] == "credential"
    }));

    // The daemon takes the rename with its own write and issues itself a
    // credential under the new name in a renewal round it starts for that:
    // the round that comes once a minute is not due yet.
    within(&[&root], 1_000, "the root kept its former name", || {
        identity_line(&root).starts_with("omega (root, fp=")
    });
}

/// The root is renamed while its clock is behind the moment its credential
/// was made: here the clock was set back after that. A credential only
/// replaces one that expires earlier, so the root cannot take one under the
/// new name yet. It tries once a minute and not one try after the other,
/// and goes by the new name once its clock has passed that moment.
#[test]
fn a_rename_of_a_root_whose_clock_was_set_back_starts_one_renewal_round() {
    let mut root = Fixture::new();
    provision_root(&root, "atlas");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    root.let_pass(BEHIND_MS);
    mesh_rename(&root, &["zeta"]);
    within(
        &[&root],
        5_000,
        "the root never took its first new name",
        || identity_line(&root).starts_with("zeta (root, fp="),
    );
    // The clock of a fixture starts again from 0 with its daemon.
    root.stop();
    rename_a_root_behind_its_credential(root, "zeta");
}

/// The same for a root whose first credential was made ahead of its clock.
/// The root has none on record as issued then, and the one the round
/// issues under the new name goes on record without being taken.
#[test]
fn a_rename_of_a_root_made_ahead_of_its_clock_takes_effect_once_the_clock_has_passed() {
    let root = Fixture::new();
    provision_root_at(&root, "atlas", BEHIND_MS);
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    rename_a_root_behind_its_credential(root, "atlas");
}

const BEHIND_MS: u64 = 31_000;

/// Start `root`, which has a credential under `name` that was made at most
/// `BEHIND_MS` and a few seconds after its clock starts, and rename it.
fn rename_a_root_behind_its_credential(mut root: Fixture, name: &str) {
    let leaf = Fixture::new();
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    root.start();
    let addr = wait_listening(&root);
    let rt = mesh_rt();
    let mut link = dial_on(&rt, local_identity(&leaf), &addr, 0).unwrap();
    wait_peer_state(&root, "connected");

    // A renewal round that issues a credential tells the linked devices of
    // it in one bundle.
    mesh_rename(&root, &["omega"]);
    root.let_pass(500);
    rt.block_on(read_frame(&mut link, |frame| {
        frame["type"] == "credential_bundle"
    }));
    let mut rounds = 1;
    let quiet = Duration::from_millis(500);
    while let Ok(text) = rt.block_on(async { tokio::time::timeout(quiet, link.read_text()).await })
    {
        let frame: Value = serde_json::from_str(&text.expect("the root closed the link")).unwrap();
        rounds += usize::from(frame["type"] == "credential_bundle");
        assert!(rounds < 10, "each renewal round started the next");
    }
    assert_eq!(rounds, 1, "one rename started more than one renewal round");
    let shown = identity_line(&root);
    assert!(shown.starts_with(&format!("{name} (root, fp=")), "{shown}");
    drop(link);

    within(
        &[&root],
        BEHIND_MS + 65_000,
        "the root never took its new name",
        || identity_line(&root).starts_with("omega (root, fp="),
    );
}

/// A machine that becomes the root while its links are up calls the devices
/// it is linked to what the registry it was handed calls them.
#[test]
fn a_machine_that_becomes_the_root_names_its_links_as_the_registry_does() {
    let [mut root, hub, leaf] = root_hub_and_leaf();
    // The leaf is renamed while the root's daemon is stopped. The root
    // issues the leaf's credential in its first renewal round, a minute
    // after it starts, which has not come yet: the hub, which the leaf is
    // linked to, has it under its former name.
    root.stop();
    mesh_rename(&root, &["leaf", "twig"]);
    root.start();
    let mesh = [&root, &hub, &leaf];
    let before = sorted(&["atlas", "hub", "leaf"]);
    settle(&mesh, "the root and the hub never linked up again", || {
        known_machines(&root) == sorted(&["atlas", "hub"]) && known_machines(&hub) == before
    });
    for fixture in [&root, &hub] {
        fixture.let_pass(DRAIN_GRACE_MS + 1_000);
    }
    assert_eq!(known_machines(&hub), before);

    let (ok, _, stderr) = run_cli(&root, &["mesh", "transfer-root", &device_fp(&hub)]);
    assert!(ok, "{stderr}");
    assert!(
        ready_mesh(&hub).root.is_some(),
        "the hub did not become the root"
    );
    settle(
        &mesh,
        "the new root kept the former name of the device",
        || known_machines(&hub) == sorted(&["atlas", "hub", "twig"]),
    );
    assert_eq!(peer_names(&hub), sorted(&["atlas", "twig"]));
}

/// The device `fixture` shows as the root, by its fingerprint.
fn shown_root(fixture: &Fixture) -> Option<String> {
    let (ok, stdout, stderr) = run_cli(fixture, &["mesh", "status", "--json"]);
    assert!(ok, "{stderr}");
    let status: Value = serde_json::from_str(&stdout).unwrap();
    status["mesh"]["root_device_fp"].as_str().map(str::to_string)
}

#[test]
fn a_member_shows_which_device_is_the_root_until_the_statement_expires() {
    let [mut root, mut leaf] = [(); 2].map(|()| Fixture::new());
    connect_listed_pair(&mut root, &mut leaf);
    let root_fp = Some(device_fp(&root));
    settle(&[&root, &leaf], "the member never learned of the root", || {
        shown_root(&leaf) == root_fp
    });
    assert_eq!(shown_root(&root), root_fp);

    // Four days on, the root has stated it again, for seven days from then.
    // By the clock of the member the first statement expires after that.
    const DAY: u64 = 86_400_000;
    for fixture in [&root, &leaf] {
        advance_clock(fixture, 4 * DAY);
    }
    advance_clock(&leaf, 5 * DAY);
    settle(&[&root, &leaf], "the root did not renew its statement", || {
        shown_root(&leaf) == root_fp
    });
    // A root that is gone, or runs a version that states nothing.
    root.stop();
    advance_clock(&leaf, 8 * DAY);
    assert_eq!(shown_root(&leaf), None);
}

#[test]
fn a_member_learns_of_the_root_and_of_its_transfer_through_another_member() {
    let [root, hub, leaf] = root_hub_and_leaf();
    let mesh = [&root, &hub, &leaf];
    let all_show = |fp: String| mesh.iter().all(|fixture| shown_root(fixture).as_ref() == Some(&fp));
    settle(&mesh, "a member never learned of the root", || {
        all_show(device_fp(&root))
    });

    let (ok, _, stderr) = run_cli(&root, &["mesh", "transfer-root", &device_fp(&hub)]);
    assert!(ok, "{stderr}");
    settle(&mesh, "a machine still shows the former root", || {
        all_show(device_fp(&hub))
    });
    // The former root does not claim it back.
    for _ in 0..3 {
        for fixture in mesh {
            fixture.let_pass(61_000);
        }
    }
    assert!(all_show(device_fp(&hub)));
}

/// The root's end of the link is played here, with statements it would not
/// send. None of them is taken, and what else is in their frames is.
#[test]
fn a_statement_about_the_root_that_is_not_valid_is_left_out_of_its_frame() {
    use pi_famulus::intercom::mesh::identity::RootAuthority;
    let [root, mut leaf, other] = [(); 3].map(|()| Fixture::new());
    provision_root(&root, "atlas");
    provision_root(&other, "other");
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    configure_mesh(&leaf, "[mesh]\nlisten = '127.0.0.1:0'\n");
    leaf.start();
    let addr = wait_listening(&leaf);
    leaf.let_pass(10 * 60_000);
    let now = 10 * 60_000;
    let rt = mesh_rt();
    let mut link = dial_on(&rt, local_identity(&root), &addr, now).unwrap();
    wait_peer_state(&leaf, "connected");

    let load = |fixture: &Fixture| RootAuthority::load(&fixture.root.join("state/mesh")).unwrap();
    let (authority, foreign) = (load(&root), load(&other));
    let device = local_identity(&root).device_spki().to_vec();
    let signed = |by: &RootAuthority, at: u64, validity: u64| {
        json!(test_b64(&by.sign_root_device(&device, at, validity).unwrap()))
    };
    const DAY: u64 = 86_400_000;
    let mut forged = authority.sign_root_device(&device, now, DAY).unwrap();
    *forged.last_mut().unwrap() ^= 1;
    let frames = [
        ("no statement", Value::Null),
        ("not text", json!({"fp": "root"})),
        ("not base64", json!("?")),
        ("not a statement", json!(test_b64(b"root"))),
        ("a forged one", json!(test_b64(&forged))),
        ("one of another mesh", signed(&foreign, now, DAY)),
        ("one that has expired", signed(&authority, 0, 60_000)),
        ("one from the future", signed(&authority, now + 3_600_000, DAY)),
    ];
    let mut send = |statement: &Value, known: &str, addr: &str| {
        let mut frame = json!({"type": "mesh_endpoints", "v": 1, "listen_port": 0, "addrs": [],
            "known": [{"fp": known, "name": "", "addrs": [addr]}]});
        if !statement.is_null() {
            frame["root_device"] = statement.clone();
        }
        rt.block_on(link.send_text(&frame.to_string())).unwrap();
    };
    for (i, (what, statement)) in frames.iter().enumerate() {
        // The peer book has the address once the frame is dealt with.
        let addr = format!("203.0.113.{}:7447", i + 1);
        send(statement, &format!("{i:064x}"), &addr);
        let book = leaf.root.join("state/mesh/mesh-peers.json");
        within(&[&leaf], 5_000, &format!("the frame with {what} was not read"), || {
            fs::read_to_string(&book).is_ok_and(|book| book.contains(&addr))
        });
        assert_eq!(shown_root(&leaf), None, "{what} was taken");
    }
    // The link is the one it was: a valid statement on it is taken.
    send(&signed(&authority, now, DAY), &"a".repeat(64), "203.0.113.99:7447");
    within(&[&leaf], 5_000, "the valid statement was not taken", || {
        shown_root(&leaf) == Some(device_fp(&root))
    });
    assert_eq!(daemon_status(&leaf)["mesh"]["liveSockets"], 1);
}

/// Two devices of one name, of which the second answers at the address the
/// first had. The root keeps an entry for the first, whose session it has
/// an idle subscription on. A change of the registry does not make that
/// entry a machine the name can mean, and the device is named again when it
/// links again.
#[test]
fn a_device_that_lost_its_address_is_named_again_only_when_it_links_again() {
    let mut root = Fixture::new();
    let [old, new] = [(); 2].map(|()| Fixture::new());
    provision_root(&root, "atlas");
    for leaf in [&old, &new] {
        join_from(&root, leaf, "leaf");
        redeem_member(&root, leaf);
    }
    let rt = mesh_rt();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let at_leaf = listener.local_addr().unwrap();
    configure_mesh(
        &root,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{at_leaf}'\n"),
    );
    root.start();
    let mut first = accept_dial(&rt, &listener, &old);
    rt.block_on(first.send_text(RAW_MEMBER_SESSIONS)).unwrap();
    wait_listed(&root, "pi/dest");

    let mut watcher = root.plugin("watcher", "busy");
    let subscribing = thread::spawn(move || {
        let reply = watcher.ok(json!({"op":"subscribe_idle","to":"pi/dest"}));
        (reply, watcher)
    });
    rt.block_on(async {
        let asked = read_frame(&mut first, |frame| frame["type"] == "idle_subscribe").await;
        let reply = json!({
            "type":"idle_subscribe","id":asked["id"],"rpc_reply":true,
            "subscription_id":asked["subscription_id"],"status":"subscribed",
        });
        first.send_text(&reply.to_string()).await.unwrap();
    });
    let (subscribed, _watcher) = subscribing.join().unwrap();
    assert_eq!(subscribed["status"], "subscribed", "{subscribed}");

    drop(first);
    let _second = accept_next_dial(&rt, &listener, &new, &root);
    within(&[&root], 5_000, "the second device never linked", || {
        peer_fps(&root, "connected") == [device_fp(&new)]
    });
    assert_eq!(known_machines(&root), sorted(&["atlas", "leaf"]));

    mesh_rename(&root, &["omega"]);
    within(
        &[&root],
        5_000,
        "the root never took the change of its registry",
        || identity_line(&root).starts_with("omega (root, fp="),
    );
    assert_eq!(
        known_machines(&root),
        sorted(&["leaf", "omega"]),
        "the entry of the first device has its name back"
    );

    let addr = wait_listening(&root);
    let _again = dial_on(&rt, local_identity(&old), &addr, 0).unwrap();
    let labels = [&old, &new].map(|leaf| format!("leaf#{}", &device_fp(leaf)[..8]));
    let both = sorted(&[&labels[0], &labels[1], "omega"]);
    within(
        &[&root],
        5_000,
        "the first device is not named on its new link",
        || known_machines(&root) == both,
    );
}

/// The devices whose rows are in `state`, by fingerprint.
fn peer_fps(fixture: &Fixture, state: &str) -> Vec<String> {
    let rows = live_rows(fixture).into_iter();
    rows.filter(|row| {
        row["state"]
            .as_str()
            .is_some_and(|at| at.starts_with(state))
    })
    .map(|row| row["fingerprint"].as_str().unwrap_or_default().to_string())
    .collect()
}

/// A machine that becomes the root while its links are up closes the link
/// to a device that the registry it was handed revokes. Only the root
/// knows of a revocation: the machine was linked to the device as one
/// member is to another.
#[test]
fn a_machine_that_becomes_the_root_closes_its_link_to_a_device_the_registry_revokes() {
    let [root, hub, leaf] = root_hub_and_leaf();
    let mesh = [&root, &hub, &leaf];
    // The root has no link to the leaf, and tells no machine of the
    // revocation: the hub keeps its link to the leaf.
    let (ok, _, stderr) = run_cli(&root, &["mesh", "revoke", "leaf"]);
    assert!(ok, "{stderr}");
    for fixture in mesh {
        fixture.let_pass(1_000);
    }
    assert_eq!(known_machines(&hub), sorted(&["atlas", "hub", "leaf"]));
    let before = handshakes(&[&root]);

    let (ok, _, stderr) = run_cli(&root, &["mesh", "transfer-root", &device_fp(&hub)]);
    assert!(ok, "{stderr}");
    assert!(
        ready_mesh(&hub).root.is_some(),
        "the hub did not become the root"
    );
    let left = sorted(&["atlas", "hub"]);
    within(
        &mesh,
        2_000,
        "the new root kept its link to a device that its registry revokes",
        || known_machines(&hub) == left,
    );
    let closed = format!(
        "root closed the mesh link of {}: member is revoked",
        device_fp(&leaf)
    );
    wait_root_handshake_log(&hub, &closed);
    // The leaf dials the hub again, and the hub, which is the root now,
    // refuses it.
    for fixture in mesh {
        fixture.let_pass(3_000);
    }
    wait_root_handshake_log(&hub, "inbound handshake: Revoked");
    assert_eq!(known_machines(&hub), left);
    let status = daemon_status(&leaf);
    assert!(
        no_connected_link(&leaf) && status["mesh"]["liveSockets"] == 0,
        "{status}"
    );
    // The hub did not start its mesh anew: its link to the machine that
    // was the root is the one it had.
    assert_eq!(
        handshakes(&[&root]),
        before,
        "the link between the two was opened again"
    );
}

/// A machine that becomes the root may be unable to read the registry it
/// was handed at that moment. It keeps its links then, the one the root
/// handed its key over among them: the transfer completes and one machine
/// holds the root key. Its log says that it could not ask the registry,
/// and calls no device revoked.
#[test]
fn a_new_root_that_cannot_read_its_registry_keeps_its_links() {
    let [root, mut hub, leaf] = root_hub_and_leaf();
    // While this file exists, the hub fails to read a registry it is handed.
    let fault = hub.root.join("fail-registry-read");
    hub.stop();
    hub.start_with(
        &[],
        &[(
            "PI_FAMULUS_MESH_FAIL_REGISTRY_READ",
            &fault.to_string_lossy(),
        )],
    );
    let mesh = [&root, &hub, &leaf];
    let linked = sorted(&["atlas", "hub", "leaf"]);
    settle(&mesh, "the hub never linked to the other two again", || {
        known_machines(&hub) == linked && known_machines(&root) == sorted(&["atlas", "hub"])
    });

    fs::write(&fault, b"").unwrap();
    let (ok, _, stderr) = run_cli(&root, &["mesh", "transfer-root", &device_fp(&hub)]);
    assert!(ok, "the transfer failed: {stderr}");
    assert!(
        ready_mesh(&hub).root.is_some() && ready_mesh(&root).root.is_none(),
        "the root key is not held by the hub alone"
    );
    fs::remove_file(&fault).unwrap();
    for fixture in mesh {
        fixture.let_pass(1_000);
    }
    assert_eq!(known_machines(&hub), linked, "the new root closed a link");
    wait_root_handshake_log(
        &hub,
        "could not ask its registry about the devices it is linked to",
    );
    let logs = ["serve.log", "manager/manager.log", "manager/daemon.stderr"]
        .map(|path| fs::read_to_string(hub.root.join(path)).unwrap_or_default())
        .join("\n");
    assert!(!logs.contains("root closed the mesh link"), "{logs}");
}

/// The registry a root hands over calls the root's own device revoked only
/// when it was written by hand: `mesh revoke` refuses the machine it runs
/// on. The machine that takes the root over keeps the link the registry
/// came over all the same, and answers the root on it. It says so in its
/// log, and closes that link when its registry next changes.
#[test]
fn a_new_root_answers_the_root_that_its_registry_revokes() {
    let [root, hub, leaf] = root_hub_and_leaf();
    let path = root.root.join("state/mesh/mesh-registry.json");
    let mut registry: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    registry["revoked"]
        .as_array_mut()
        .unwrap()
        .push(json!(device_fp(&root)));
    fs::write(&path, serde_json::to_vec(&registry).unwrap()).unwrap();
    root.let_pass(500);

    let (ok, _, stderr) = run_cli(&root, &["mesh", "transfer-root", &device_fp(&hub)]);
    assert!(ok, "the transfer failed: {stderr}");
    assert!(
        ready_mesh(&hub).root.is_some() && ready_mesh(&root).root.is_none(),
        "the root key is not held by the hub alone"
    );
    let former = device_fp(&root);
    wait_root_handshake_log(
        &hub,
        &format!("the registry revokes {former}, which handed it over with the root key"),
    );
    assert_eq!(known_machines(&hub), sorted(&["atlas", "hub", "leaf"]));

    let (ok, _, stderr) = run_cli(&hub, &["mesh", "invite"]);
    assert!(ok, "{stderr}");
    wait_root_handshake_log(
        &hub,
        &format!("root closed the mesh link of {former}: member is revoked"),
    );
    let mesh = [&root, &hub, &leaf];
    within(
        &mesh,
        2_000,
        "the new root kept its link to the device its registry revokes",
        || no_connected_link(&root),
    );
    // The two dial each other again, and the hub admits no revoked device.
    for fixture in mesh {
        fixture.let_pass(3_000);
    }
    assert!(no_connected_link(&root), "{}", daemon_status(&root));
}

/// A device may be on its way in while the machine becomes the root. The
/// machine admitted it as one member admits another, without a registry,
/// and asks the registry it was handed about it as about the devices it is
/// linked to: the link of the device does not show.
#[test]
fn a_device_on_its_way_in_while_a_machine_becomes_the_root_is_held_to_the_registry() {
    let [root, mut hub, mut leaf] = root_hub_and_leaf();
    // While the hold file exists, the hub stops between authorizing a
    // device and showing its link.
    let hold = hub.root.join("hold-admission");
    let held = hub.root.join("hold-admission.held");
    leaf.stop();
    hub.stop();
    hub.start_with(
        &[],
        &[("PI_FAMULUS_MESH_HOLD_ADMISSION", &hold.to_string_lossy())],
    );
    let linked = sorted(&["atlas", "hub"]);
    settle(
        &[&root, &hub],
        "the hub never linked to the root again",
        || known_machines(&hub) == linked && known_machines(&root) == linked,
    );
    let (ok, _, stderr) = run_cli(&root, &["mesh", "revoke", "leaf"]);
    assert!(ok, "{stderr}");
    root.let_pass(500);

    // The leaf dials the hub, which is a member and admits it.
    fs::write(&hold, b"").unwrap();
    leaf.start();
    let deadline = Instant::now() + TIMEOUT;
    while !held.exists() {
        assert!(Instant::now() < deadline, "the hub never admitted the leaf");
        thread::sleep(Duration::from_millis(10));
    }
    let (ok, _, stderr) = run_cli(&root, &["mesh", "transfer-root", &device_fp(&hub)]);
    assert!(ok, "{stderr}");
    assert!(
        ready_mesh(&hub).root.is_some(),
        "the hub did not become the root"
    );
    fs::remove_file(&hold).unwrap();

    let refused = format!(
        "root refused mesh admission of {}: member is revoked",
        device_fp(&leaf)
    );
    wait_root_handshake_log(&hub, &refused);
    assert_eq!(known_machines(&hub), linked);
}

/// The root goes by its registry for a member it has no link to as well: a
/// device that is renamed while it is away is listed under its new name.
#[test]
fn the_root_lists_a_renamed_member_it_has_no_link_to_under_its_new_name() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "atlas");
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    // The root has an address on record for the leaf, where nothing answers.
    recorded_for(&root, &device_fp(&leaf), "leaf", "127.0.0.1:1");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start();
    let tried = |rows: &[Value]| rows.len() == 1 && rows[0]["state"] == "backoff";
    let rows = wait_status_rows(
        &root,
        "the root never dialled the address of the leaf",
        tried,
    );
    assert_eq!(rows[0]["name"], "leaf", "{rows:?}");

    mesh_rename(&root, &["leaf", "twig"]);
    root.let_pass(500);
    let rows = wait_status_rows(
        &root,
        "the root never dialled the address of the leaf again",
        tried,
    );
    assert_eq!(rows[0]["name"], "twig", "{rows:?}");
    let text = mesh_status_text(&root);
    let section = peers_section(&text);
    assert_eq!(section[0], "peers:    1 device, 0 connected", "{text}");
    assert_eq!(section[1].split_whitespace().next(), Some("twig"), "{text}");
    assert!(!text.contains("leaf"), "{text}");
}

/// An invite lists addresses of the machines of its mesh, as text that the
/// machine which made it wrote. A joining machine records the ones it can
/// dial, under names that hold nothing but text, and says how many it left.
#[test]
fn a_joining_machine_records_only_addresses_it_can_dial() {
    use pi_famulus::intercom::mesh::identity::RootAuthority;
    let root = Fixture::new();
    let member = Fixture::new();
    provision_root(&root, "atlas");
    let hints = vec![
        format!("peer:castle.example:7447#{}@castle", "ab".repeat(32)),
        "peer:[2001:db8::7]:7447".to_string(),
        "peer:fd7a::7:7447".to_string(),
        "peer:fe80::7%en0:7447".to_string(),
        format!(
            "peer:192.0.2.10:7447#{}@ghost\u{202e}\u{1b}[2K name",
            "cd".repeat(32)
        ),
        // A space, text that reads like the columns of a status row, and a
        // character that reverses what follows it.
        "peer:192.0.2.7:7447 connected-outbound".to_string(),
        "peer:minis  backoff  192.0.2.9:7447".to_string(),
        "peer:192.0.2.8:7447\u{202e}".to_string(),
    ];
    let token = RootAuthority::load(&root.root.join("state/mesh"))
        .unwrap()
        .create_invite(0, 3_600_000, hints)
        .unwrap();
    fs::create_dir_all(member.root.join("state")).unwrap();
    let joined = join(&mesh_home(&member), token.expose_secret(), Some("beta"), 0).unwrap();
    assert!(joined.stderr.contains("3 addresses"), "{joined:?}");
    assert!(
        !joined.stderr.contains('\u{202e}') && !joined.stderr.contains("backoff"),
        "{joined:?}"
    );

    let book = pi_famulus::intercom::mesh::peers::load_peers(&member.root.join("state"));
    let mut recorded: Vec<(&str, &str)> = book
        .peers
        .iter()
        .flat_map(|peer| {
            peer.addresses
                .iter()
                .map(move |at| (at.addr.as_str(), peer.name.as_str()))
        })
        .collect();
    recorded.sort_unstable();
    assert_eq!(
        recorded,
        [
            ("192.0.2.10:7447", "ghost[2K name"),
            ("[2001:db8::7]:7447", ""),
            ("castle.example:7447", "castle"),
            ("fd7a::7:7447", ""),
            ("fe80::7%en0:7447", ""),
        ]
    );
    // `mesh peers add` takes the same addresses and no others.
    let (ok, _, stderr) = run_cli(
        &member,
        &["mesh", "peers", "add", "minis  backoff  192.0.2.9:7447"],
    );
    assert!(!ok && stderr.contains("invalid peer address"), "{stderr}");
    for addr in ["minis.example:7447", "fd7a::9:7447", "fe80::9%en0:7447"] {
        let (ok, _, stderr) = run_cli(&member, &["mesh", "peers", "add", addr]);
        assert!(ok, "{addr}: {stderr}");
    }
    // A root does not make an invite for an address that the machines which
    // join would leave out.
    let home = mesh_home(&root);
    let refused = invite_with_options(
        &home,
        Some("1h"),
        Some("minis  backoff  192.0.2.9:7447"),
        true,
        false,
        0,
    );
    let refused = refused.expect_err("an invite was made for text that is no address");
    assert!(
        refused.contains("invalid invite address") && refused.contains("host:port"),
        "{refused}"
    );
    invite_with_options(&home, Some("1h"), Some("fd7a::1:7447"), true, false, 0).unwrap();
}

// A change of the root's registry alone. `mesh invite`, `mesh rename` and
// `mesh revoke` write the registry behind the root's daemon, which looks at
// its identity files every 250 ms. It takes a registry that changed as it is
// now and keeps its links and its listener; any other change of those files
// starts its mesh anew.

/// A root and two members, named as given and each linked to the other two,
/// with the address the root listens on and the time their clocks started
/// at. That is the time of day, which `mesh invite` and `mesh join` stamp
/// what they write with. The root listens on a port the system chose: a
/// listener that is bound again is at another port. A daemon of another test
/// may still dial that port from the time it was another listener's, so the
/// handshakes to compare are those of the members. They listen on reserved
/// ports, and every link of the root is a link of one of them.
fn trio_on_a_system_port(names: [&str; 3]) -> ([Fixture; 3], String, u64) {
    trio_with_the_root_at(names, "127.0.0.1:0")
}

/// The same, with the root's `mesh.listen` as given.
fn trio_with_the_root_at(names: [&str; 3], root_listen: &str) -> ([Fixture; 3], String, u64) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let start = now.to_string();
    let clock = [("PI_FAMULUS_TEST_CLOCK_START_MS", start.as_str())];
    let mut root = Fixture::new();
    let mut second = Fixture::new();
    let mut third = Fixture::new();
    provision_root_at(&root, names[0], now);
    join_from_at(&root, &second, names[1], now);
    join_from_at(&root, &third, names[2], now);
    let [at_second, at_third] =
        std::array::from_fn(|_| reserve_addr().local_addr().unwrap().to_string());
    configure_mesh(&root, &format!("[mesh]\nlisten = '{root_listen}'\n"));
    root.start_with(&[], &clock);
    let addr_root = wait_listening(&root);
    configure_mesh(
        &second,
        &format!("[mesh]\nlisten = '{at_second}'\n[[mesh.peers]]\naddress = '{addr_root}'\n"),
    );
    second.start_with(&[], &clock);
    wait_member(&second);
    let addr_second = wait_listening(&second);
    configure_mesh(
        &third,
        &format!(
            "[mesh]\nlisten = '{at_third}'\n[[mesh.peers]]\naddress = '{addr_root}'\n[[mesh.peers]]\naddress = '{addr_second}'\n"
        ),
    );
    third.start_with(&[], &clock);
    wait_member(&third);
    let all = sorted(&names);
    settle(
        &[&root, &second, &third],
        "the three machines never linked up",
        || {
            [&root, &second, &third]
                .iter()
                .all(|fixture| known_machines(fixture) == all)
        },
    );
    // A credential only replaces an earlier one: let the root's clock move
    // past the moment it admitted the members.
    root.let_pass(1_000);
    ([root, second, third], addr_root, now)
}

/// The handshakes each daemon of `mesh` has begun since it started. Every
/// link a daemon opens, and every one it is asked for, begins with one. That
/// includes a dial from outside the test, which a listener on a port the
/// system chose can get: compare the counts of daemons on reserved ports.
fn handshakes(mesh: &[&Fixture]) -> Vec<u64> {
    mesh.iter()
        .map(|fixture| {
            daemon_status(fixture)["mesh"]["handshakes"]
                .as_u64()
                .unwrap()
        })
        .collect()
}

/// Wait until no daemon of `mesh` opens a link any more: the links they
/// have are the ones they keep. Returns the handshake counts of `counted`,
/// the daemons of it that nothing outside the test dials.
fn at_rest(mesh: &[&Fixture], counted: &[&Fixture]) -> Vec<u64> {
    let deadline = Instant::now() + RESPONSE_TIMEOUT;
    let mut seen = handshakes(counted);
    loop {
        // Longer than a connection that another replaced is still read.
        for fixture in mesh {
            fixture.let_pass(DRAIN_GRACE_MS + 1_000);
        }
        let now = handshakes(counted);
        if now == seen {
            return now;
        }
        assert!(
            Instant::now() < deadline,
            "the mesh never came to rest: {seen:?}, then {now:?}"
        );
        seen = now;
    }
}

/// Step the clock of every daemon in `mesh` until `done` holds, for at most
/// `budget_ms` of daemon time. What one daemon has sent another arrives in
/// time of day, which is waited for once the budget is spent.
fn within(mesh: &[&Fixture], budget_ms: u64, waiting_for: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..budget_ms / 250 {
        if done() {
            return;
        }
        for fixture in mesh {
            fixture.let_pass(250);
        }
    }
    let deadline = Instant::now() + TIMEOUT;
    while !done() {
        assert!(
            Instant::now() < deadline,
            "{waiting_for} within {budget_ms} ms of daemon time"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// `mesh invite` on a running root: the root and its two members keep the
/// links they have, the root keeps its listener, and a fourth machine joins
/// with the invite.
#[test]
fn an_invite_made_on_a_running_root_opens_no_link_again() {
    let ([root, beta, gamma], listening, _) = trio_on_a_system_port(["atlas", "beta", "gamma"]);
    let mesh = [&root, &beta, &gamma];
    let before = at_rest(&mesh, &[&beta, &gamma]);

    let (ok, token, stderr) = run_cli(&root, &["mesh", "invite", "--ttl", "1h"]);
    assert!(ok, "mesh invite failed: {stderr}");
    for fixture in mesh {
        fixture.let_pass(2_000);
    }
    assert_eq!(
        handshakes(&[&beta, &gamma]),
        before,
        "a link was opened again after `mesh invite`"
    );
    assert_eq!(
        wait_listening(&root),
        listening,
        "the root bound its listener again after `mesh invite`"
    );

    let mut delta = Fixture::new();
    configure_mesh(
        &delta,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{listening}'\n"),
    );
    let start = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis()
        .to_string();
    delta.start_with(&[], &[("PI_FAMULUS_TEST_CLOCK_START_MS", start.as_str())]);
    let (ok, _, stderr) = run_cli(&delta, &["mesh", "join", token.trim(), "--name", "delta"]);
    assert!(ok, "mesh join failed: {stderr}");
    wait_member(&delta);
    settle(
        &[&root, &beta, &gamma, &delta],
        "the machine that joined never linked to the root",
        || {
            known_machines(&root).contains(&"delta".to_string())
                && known_machines(&delta).contains(&"atlas".to_string())
        },
    );
    assert_eq!(
        wait_listening(&root),
        listening,
        "the root bound its listener again"
    );
}

/// `mesh rename` of a linked member: every machine shows the new name within
/// a few seconds, over the links they have.
#[test]
fn renaming_a_linked_member_opens_no_link_again() {
    let ([root, beta, gamma], listening, _) = trio_on_a_system_port(["atlas", "beta", "gamma"]);
    let mesh = [&root, &beta, &gamma];
    let before = at_rest(&mesh, &[&beta, &gamma]);

    mesh_rename(&root, &["beta", "delta"]);
    within(
        &mesh,
        5_000,
        "a machine kept the former name of the device",
        || beta_is_delta(&root, &beta, &gamma),
    );
    assert_eq!(ready_mesh(&beta).name, "delta");
    for fixture in mesh {
        fixture.let_pass(2_000);
    }
    assert_eq!(
        handshakes(&[&beta, &gamma]),
        before,
        "a link was opened again for the rename"
    );
    assert_eq!(
        wait_listening(&root),
        listening,
        "the root bound its listener again for the rename"
    );
    assert!(
        beta_is_delta(&root, &beta, &gamma),
        "the new name did not last"
    );
}

/// `mesh rename` of the root itself, with its links up.
#[test]
fn renaming_the_root_opens_no_link_again() {
    let ([root, beta, gamma], listening, _) = trio_on_a_system_port(["atlas", "beta", "gamma"]);
    let mesh = [&root, &beta, &gamma];
    let before = at_rest(&mesh, &[&beta, &gamma]);

    mesh_rename(&root, &["omega"]);
    let machines = sorted(&["beta", "gamma", "omega"]);
    let renamed = || {
        mesh.iter()
            .all(|fixture| known_machines(fixture) == machines)
            && peer_names(&beta) == sorted(&["gamma", "omega"])
            && peer_names(&gamma) == sorted(&["beta", "omega"])
            && identity_line(&root).starts_with("omega (root, fp=")
    };
    within(
        &mesh,
        5_000,
        "a machine kept the former name of the root",
        renamed,
    );
    for fixture in mesh {
        fixture.let_pass(2_000);
    }
    assert_eq!(
        handshakes(&[&beta, &gamma]),
        before,
        "a link was opened again for the rename"
    );
    assert_eq!(
        wait_listening(&root),
        listening,
        "the root bound its listener again for the rename"
    );
    assert!(renamed(), "the new name did not last");
}

/// `mesh revoke` of a linked member closes the root's link to it. The root
/// keeps its listener and its link to the other member.
#[test]
fn revoking_a_linked_member_closes_its_link_and_no_other() {
    let ([root, beta, gamma], listening, _) = trio_on_a_system_port(["atlas", "beta", "gamma"]);
    let mesh = [&root, &beta, &gamma];
    let before = at_rest(&mesh, &[&gamma]);

    let (ok, _, stderr) = run_cli(&root, &["mesh", "revoke", "beta"]);
    assert!(ok, "mesh revoke failed: {stderr}");
    let left = sorted(&["atlas", "gamma"]);
    within(
        &[&root],
        1_000,
        "the root kept its link to the device it revoked",
        || known_machines(&root) == left && daemon_status(&root)["mesh"]["liveSockets"] == 1,
    );
    // The root's log says which link it closed, and why.
    let closed = format!(
        "root closed the mesh link of {}: member is revoked",
        device_fp(&beta)
    );
    wait_root_handshake_log(&root, &closed);
    // The root and the revoked device dial each other again, and the root
    // refuses each time.
    for fixture in mesh {
        fixture.let_pass(2_000);
    }
    assert_eq!(
        known_machines(&root),
        left,
        "the root linked to the device it revoked"
    );
    assert_eq!(daemon_status(&root)["mesh"]["liveSockets"], 1);
    // The third machine dialled the root when it started, and not since.
    assert_eq!(
        handshakes(&[&gamma]),
        before,
        "the link of another member was opened again"
    );
    assert_eq!(
        wait_listening(&root),
        listening,
        "the root bound its listener again for the revocation"
    );
}

/// `mesh revoke` of a device the root has no link to closes none.
#[test]
fn revoking_a_device_that_is_not_linked_opens_no_link_again() {
    let ([root, beta, gamma], listening, now) = trio_on_a_system_port(["atlas", "beta", "gamma"]);
    let mesh = [&root, &beta, &gamma];
    // A fourth machine holds an invite and has not connected.
    let outsider = Fixture::new();
    join_from_at(&root, &outsider, "delta", now);
    let before = at_rest(&mesh, &[&beta, &gamma]);

    let (ok, _, stderr) = run_cli(&root, &["mesh", "revoke", &device_fp(&outsider)]);
    assert!(ok, "mesh revoke failed: {stderr}");
    for fixture in mesh {
        fixture.let_pass(2_000);
    }
    assert_eq!(
        handshakes(&[&beta, &gamma]),
        before,
        "a link was opened again for the revocation"
    );
    assert_eq!(
        wait_listening(&root),
        listening,
        "the root bound its listener again for the revocation"
    );
    assert!(
        dial_on(&mesh_rt(), local_identity(&outsider), &listening, now).is_err(),
        "the root admitted a device it had revoked"
    );
}

/// The root authorizes a device and then shows its link. A revocation it
/// takes in between finds no link to close, so the root asks its registry
/// about the devices on their way in as it asks about the linked ones, and
/// the link of one that the registry revokes does not show.
#[test]
fn a_device_revoked_while_the_root_admits_it_gets_no_link() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    provision_root(&root, "atlas");
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    // While the hold file exists, the root stops between authorizing a
    // device and showing its link.
    let hold = root.root.join("hold-admission");
    let held = root.root.join("hold-admission.held");
    root.start_with(
        &[],
        &[("PI_FAMULUS_MESH_HOLD_ADMISSION", &hold.to_string_lossy())],
    );
    let addr = wait_listening(&root);
    let rt = mesh_rt();
    fs::write(&hold, b"").unwrap();
    let mut link = dial_on(&rt, local_identity(&leaf), &addr, 0).unwrap();
    let deadline = Instant::now() + TIMEOUT;
    while !held.exists() {
        assert!(
            Instant::now() < deadline,
            "the root never authorized the device"
        );
        thread::sleep(Duration::from_millis(10));
    }

    revoke(&mesh_home(&root), Some(&device_fp(&leaf)), None).unwrap();
    // The root takes the registry as it is now. The device has no link yet.
    root.let_pass(500);
    assert_eq!(
        wait_listening(&root),
        addr,
        "the root bound its listener again for the revocation"
    );
    fs::remove_file(&hold).unwrap();

    assert!(
        closed(&rt, &mut link),
        "a device revoked during its admission kept its connection"
    );
    root.let_pass(500);
    let status = daemon_status(&root);
    assert!(
        no_connected_link(&root) && status["mesh"]["liveSockets"] == 0,
        "{status}"
    );
    // The renewal round that the root starts for the change writes the
    // registry and the root's own credential. The root takes both as its
    // own, with the revoked device still on its way in.
    assert_eq!(
        wait_listening(&root),
        addr,
        "the root started its mesh anew after the revocation"
    );
}

/// A revocation can reach the registry while the root's daemon is about to
/// write the registry itself, to admit another device, and the daemon then
/// takes it with its own write. It asks the registry about the devices on
/// their way in there as well: one that it authorized before the
/// revocation, and whose link does not show yet, gets no link.
#[test]
fn a_device_on_its_way_in_revoked_during_a_registry_write_gets_no_link() {
    let mut root = Fixture::new();
    let leaf = Fixture::new();
    let late = Fixture::new();
    provision_root(&root, "atlas");
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    join_from(&root, &late, "late");
    configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    // While these files exist, the root stops between authorizing a device
    // and showing its link, and between reading the state of its mesh
    // directory and writing its registry.
    let admission = root.root.join("hold-admission");
    let write = root.root.join("hold-registry-write");
    root.start_with(
        &[],
        &[
            (
                "PI_FAMULUS_MESH_HOLD_ADMISSION",
                &admission.to_string_lossy(),
            ),
            (
                "PI_FAMULUS_MESH_HOLD_REGISTRY_WRITE",
                &write.to_string_lossy(),
            ),
        ],
    );
    let addr = wait_listening(&root);
    let rt = mesh_rt();
    let reached = |what: &str, done: &dyn Fn() -> bool| {
        let deadline = Instant::now() + TIMEOUT;
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            thread::sleep(Duration::from_millis(10));
        }
    };

    // The leaf is authorized, and its link does not show yet.
    fs::write(&admission, b"").unwrap();
    let mut link = dial_on(&rt, local_identity(&leaf), &addr, 0).unwrap();
    reached("the root never authorized the leaf", &|| {
        root.root.join("hold-admission.held").exists()
    });
    // Another device redeems its invite, and the daemon is about to write
    // the registry for it.
    fs::write(&write, b"").unwrap();
    let mut joining = dial_on(&rt, local_identity(&late), &addr, 0).unwrap();
    reached("the daemon never began its registry write", &|| {
        root.root.join("hold-registry-write.held").exists()
    });
    revoke(&mesh_home(&root), Some(&device_fp(&leaf)), None).unwrap();
    fs::remove_file(&write).unwrap();
    let registry = root.root.join("state/mesh");
    let late_spki = ready_mesh(&late).device.spki().to_vec();
    reached("the daemon never wrote its registry", &|| {
        pi_famulus::intercom::mesh::identity::RootAuthority::load(&registry)
            .is_ok_and(|root| root.member_name(&late_spki).is_some())
    });
    // The root looks at its mesh directory again.
    root.let_pass(500);
    fs::remove_file(&admission).unwrap();

    // The root refuses the device. If the device came in before the root
    // had looked, the root shows its link and closes it when it has.
    assert!(
        closed(&rt, &mut link),
        "a device revoked during its admission kept its connection"
    );
    // The device that joined is sent its credential, and its link shows
    // after that: it is linked, and it alone.
    rt.block_on(read_frame(&mut joining, |frame| {
        frame["type"] == "credential"
    }));
    within(
        &[&root],
        2_000,
        "the device that joined is not the one device linked",
        || daemon_status(&root)["mesh"]["liveSockets"] == 1,
    );
    assert_eq!(
        wait_listening(&root),
        addr,
        "the root started its mesh anew for the revocation"
    );
}

/// Holds the lock on the root's registry, as a command that writes the
/// registry does while it writes: `mesh invite`, `mesh rename`, `mesh
/// revoke`. The lock is released when the file is closed.
fn lock_registry(root: &Fixture) -> fs::File {
    use std::os::fd::AsRawFd;
    // The file is there once the registry has been written under its lock.
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.root.join("state/.mesh-registry.lock"))
        .expect("the registry of the root has no lock file where its commands take the lock");
    assert_eq!(
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) },
        0,
        "the lock on the registry was not taken"
    );
    file
}

/// A link that the root shows as connected answers a request. The root has
/// asked its registry about the device by the time the link shows, and
/// does not ask it between showing the link and starting its session: a
/// read of the registry waits for as long as another process holds the
/// lock on it, and the link would have no session to answer on meanwhile.
#[test]
fn a_link_the_root_shows_answers_while_the_registry_is_locked() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    let bind = reserve_addr();
    let addr = bind.local_addr().unwrap().to_string();
    configure_mesh(&leaf, &format!("[mesh]\nlisten = '{addr}'\n"));
    configure_mesh(
        &root,
        &format!("[mesh]\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    leaf.start();
    assert_eq!(wait_listening(&leaf), addr);
    // While the hold file exists, the root stops between authorizing a
    // device and showing its link.
    let hold = root.root.join("hold-admission");
    let held = root.root.join("hold-admission.held");
    fs::write(&hold, b"").unwrap();
    root.start_with(
        &[],
        &[("PI_FAMULUS_MESH_HOLD_ADMISSION", &hold.to_string_lossy())],
    );
    let deadline = root.deadline(TIMEOUT);
    while !held.exists() {
        assert!(deadline.alive(), "the root never authorized the device");
        root.tick_within(&deadline);
    }

    // Another process holds the lock on the registry from here on.
    let lock = lock_registry(&root);
    fs::remove_file(&hold).unwrap();
    wait_peer_state(&root, "connected-outbound");
    let reply = root.connect().call(json!({"op":"status","machine":"leaf"}));
    assert!(
        reply["ok"] == true,
        "the link shows as connected and does not answer: {reply}"
    );
    drop(lock);
}

/// A link takes a request from the step that shows it. Its session starts
/// right after that step, but not within it: another thread can see the
/// link and ask for its machine first. Such a request waits for the session
/// and is answered. It was refused as `not connected to peer`, by a machine
/// that had just shown the link as connected.
#[test]
fn a_link_takes_a_request_before_its_session_has_started() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "rooty");
    join_from(&root, &leaf, "leaf");
    redeem_member(&root, &leaf);
    let bind = reserve_addr();
    let addr = bind.local_addr().unwrap().to_string();
    configure_mesh(&leaf, &format!("[mesh]\nlisten = '{addr}'\n"));
    configure_mesh(
        &root,
        &format!("[mesh]\n[[mesh.peers]]\naddress = '{addr}'\n"),
    );
    leaf.start();
    assert_eq!(wait_listening(&leaf), addr);
    // While the hold file exists, the root stops between showing a link and
    // starting its session.
    let hold = root.root.join("hold-session");
    let held = root.root.join("hold-session.held");
    fs::write(&hold, b"").unwrap();
    root.start_with(
        &[],
        &[("PI_FAMULUS_MESH_HOLD_SESSION", &hold.to_string_lossy())],
    );
    wait_peer_state(&root, "connected-outbound");
    let deadline = Instant::now() + TIMEOUT;
    while !held.exists() {
        assert!(
            Instant::now() < deadline,
            "the root never stopped before the session of the link"
        );
        thread::sleep(Duration::from_millis(10));
    }

    let mut caller = root.connect();
    let (answer, answered) = std::sync::mpsc::channel();
    let asking = thread::spawn(move || {
        let _ = answer.send(caller.call(json!({"op":"status","machine":"leaf"})));
    });
    // No answer comes while the session has not started: the request waits.
    if let Ok(reply) = answered.recv_timeout(Duration::from_millis(500)) {
        panic!("the link shows as connected and its session has not started: {reply}");
    }
    fs::remove_file(&hold).unwrap();
    let reply = answered
        .recv_timeout(TIMEOUT)
        .expect("no answer once the session had started");
    assert!(
        reply["ok"] == true,
        "the request that waited for the session was not answered: {reply}"
    );
    asking.join().unwrap();
}

/// A root that leaves its mesh and joins another one behind its daemon:
/// more than its registry changed, and the daemon starts its mesh anew
/// under the identity it finds. The members go on dialling the root's
/// address, so it is one that stays the root's: on a port the system chose
/// they would dial whichever listener was given that port next.
#[test]
fn a_root_that_joins_another_mesh_behind_its_daemon_keeps_no_link() {
    let reserved = reserve_addr().local_addr().unwrap().to_string();
    let ([root, beta, gamma], listening, now) =
        trio_with_the_root_at(["atlas", "beta", "gamma"], &reserved);
    let other = Fixture::new();
    provision_root_at(&other, "elsewhere", now);
    let token = invite(&mesh_home(&other), Some("1h"), false, now)
        .unwrap()
        .stdout;
    let own_mesh = mesh_status_json(&root)["mesh"]["mesh_id"].clone();

    leave(&mesh_home(&root), true, true, false).unwrap();
    join(&mesh_home(&root), &token, Some("atlas"), now).unwrap();
    within(
        &[&root, &beta, &gamma],
        2_000,
        "the root kept the mesh it had left",
        || {
            let status = mesh_status_json(&root);
            status["mesh"]["is_root"] == false
                && status["mesh"]["mesh_id"] != own_mesh
                && daemon_status(&root)["mesh"]["liveSockets"] == 0
                && no_connected_link(&root)
        },
    );
    // It listens where it did, for the mesh it is in now: the members of
    // the one it left dial it there and are not admitted.
    assert_eq!(wait_listening(&root), listening);
    for fixture in [&root, &beta, &gamma] {
        fixture.let_pass(2_000);
    }
    assert_eq!(known_machines(&root), ["atlas"]);
    assert!(no_connected_link(&root), "{}", daemon_status(&root));
}

/// A daemon whose `mesh.listen` is a name tells its peers that name, as it
/// is written. The address the name led its listener to follows the name
/// when another machine can reach it, which the loopback address of a
/// fixture is not. It tells them nothing else: nothing listens on that port
/// at the other addresses of the machine. One address in the place of the
/// name is told alone in the same way; a fixture cannot show that, as its
/// daemons stay on loopback, and a loopback address was always told alone.
#[test]
fn a_listener_at_a_name_that_leads_to_loopback_is_told_as_the_name_alone() {
    let port = reserve_addr().local_addr().unwrap().port();
    let listen = format!("localhost:{port}");
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "atlas");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, &format!("[mesh]\nlisten = '{listen}'\n"));
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{listen}'\n"),
    );
    root.start();
    let bound: std::net::SocketAddr = wait_listening(&root).parse().unwrap();
    assert!(
        bound.ip().is_loopback() && bound.port() == port,
        "the root listens on {bound}"
    );
    leaf.start();
    wait_member(&leaf);

    let status = mesh_status_json(&root);
    assert_eq!(
        status["mesh"]["advertised_addrs"],
        json!([listen]),
        "{status}"
    );

    // What the leaf has on record for the root. The root tells it the port
    // it listens on and the addresses it advertises in one frame, and the
    // leaf records the port with the address its link goes to: once that
    // one is on record, so is everything else the frame held.
    let fp = device_fp(&root);
    let recorded = |rows: &[Value]| -> Vec<String> {
        rows.iter()
            .filter(|row| row["fingerprint"] == fp.as_str())
            .flat_map(|row| row["all_addrs"].as_array().cloned().unwrap_or_default())
            .map(|at| at["addr"].as_str().unwrap_or_default().to_string())
            .collect()
    };
    let socket = |addr: &str| addr.parse::<std::net::SocketAddr>().ok();
    let rows = wait_status_rows(
        &leaf,
        "the leaf never recorded where the root listens",
        |rows| {
            recorded(rows)
                .iter()
                .any(|addr| socket(addr).is_some_and(|at| at.port() == port))
        },
    );
    for addr in recorded(&rows) {
        assert!(
            addr == listen || socket(&addr).is_some_and(|at| at.ip().is_loopback()),
            "the leaf was told of {addr}, where nothing listens: {rows:?}"
        );
    }
}

/// A machine tells a peer the port of its listener over a link, and the
/// peer records it with the address the link comes from. The port is told
/// only when the listener takes connections at that address. A leaf that
/// listens on 127.0.0.1 and reaches the root over ::1 does not have the
/// root record ::1 with that port, where nothing listens.
#[test]
fn a_link_that_leaves_from_an_address_the_listener_does_not_take_tells_no_port() {
    if TcpListener::bind("[::1]:0").is_err() {
        eprintln!("skipped: this machine has no IPv6 loopback address");
        return;
    }
    let at_root = format!("[::1]:{}", reserve_addr().local_addr().unwrap().port());
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "atlas");
    join_from(&root, &leaf, "leaf");
    configure_mesh(&root, &format!("[mesh]\nlisten = '{at_root}'\n"));
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{at_root}'\n"),
    );
    root.start();
    assert_eq!(wait_listening(&root), at_root);
    leaf.start();
    wait_member(&leaf);
    let at_leaf = wait_listening(&leaf);

    // The leaf tells the root its port and the address it listens on in one
    // frame: once the root has the address on record, it has dealt with all
    // the frame held.
    let fp = device_fp(&leaf);
    let recorded = |rows: &[Value]| -> Vec<String> {
        let mut addrs: Vec<String> = rows
            .iter()
            .filter(|row| row["fingerprint"] == fp.as_str())
            .flat_map(|row| row["all_addrs"].as_array().cloned().unwrap_or_default())
            .map(|at| at["addr"].as_str().unwrap_or_default().to_string())
            .collect();
        addrs.sort();
        addrs.dedup();
        addrs
    };
    let rows = wait_status_rows(
        &root,
        "the root never recorded where the leaf listens",
        |rows| recorded(rows).contains(&at_leaf),
    );
    assert_eq!(recorded(&rows), [at_leaf], "{rows:?}");
}

/// A link can be up before the listener of a machine is: here something
/// else holds its port when it starts. It has no address to tell its peer
/// then, and tells it over the same link as soon as the listener is bound.
#[test]
fn a_listener_bound_after_a_link_is_up_is_told_over_that_link() {
    let held = super::common::reserve_listener();
    let at_leaf = held.local_addr().unwrap().to_string();
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    provision_root(&root, "atlas");
    join_from(&root, &leaf, "leaf");
    // On a reserved port, as the leaf: nothing outside this test dials it.
    let at_root = reserve_addr().local_addr().unwrap().to_string();
    configure_mesh(&root, &format!("[mesh]\nlisten = '{at_root}'\n"));
    root.start();
    assert_eq!(wait_listening(&root), at_root);
    configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '{at_leaf}'\n[[mesh.peers]]\naddress = '{at_root}'\n"),
    );
    leaf.start();
    wait_member(&leaf);
    let mesh = [&root, &leaf];
    let before = at_rest(&mesh, &mesh);
    let listener = daemon_status(&leaf)["mesh"]["listener"].clone();
    assert!(
        listener
            .as_str()
            .unwrap_or_default()
            .contains("bind failed"),
        "the leaf's port was not held: {listener}"
    );

    let fp = device_fp(&leaf);
    let recorded = |rows: &[Value]| -> Vec<String> {
        rows.iter()
            .filter(|row| row["fingerprint"] == fp.as_str())
            .flat_map(|row| row["all_addrs"].as_array().cloned().unwrap_or_default())
            .map(|at| at["addr"].as_str().unwrap_or_default().to_string())
            .collect()
    };
    let rows = mesh_status_rows(&root);
    assert!(
        !recorded(&rows).contains(&at_leaf),
        "the root was told of a port nothing listens on: {rows:?}"
    );

    // The leaf waits longer after each bind that fails, up to 37.5 seconds.
    drop(held);
    within(
        &[&leaf],
        38_000,
        "the leaf never bound its listener",
        || daemon_status(&leaf)["mesh"]["listener"] == format!("listening {at_leaf}").as_str(),
    );
    wait_status_rows(
        &root,
        "the root was never told where the leaf listens",
        |rows| recorded(rows).contains(&at_leaf),
    );
    for fixture in mesh {
        fixture.let_pass(2_000);
    }
    assert_eq!(handshakes(&mesh), before, "a link was opened again");
}
