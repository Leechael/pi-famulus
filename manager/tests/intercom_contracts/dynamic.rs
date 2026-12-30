use super::*;
use std::net::{TcpListener, TcpStream};

fn manager(fixture: &Fixture) -> common::Conn {
    let mut manager =
        common::Conn::new(UnixStream::connect(fixture.root.join("manager/manager.sock")).unwrap());
    manager.hello_cli();
    manager
}

#[test]
fn only_a_cli_connection_can_hold_a_supervision_lease() {
    let mut fixture = Fixture::new();
    fixture.start();
    let mut extension =
        common::Conn::new(UnixStream::connect(fixture.root.join("manager/manager.sock")).unwrap());
    extension.hello_ext("pi-session");
    let refused = extension.request(json!({"type":"supervise"}));
    assert_ne!(refused["ok"], true, "a pi session took a supervision lease: {refused}");
    let granted = manager(&fixture).request_ok(json!({"type":"supervise"}));
    assert_eq!(granted["intercom"], "supervised", "{granted}");
}

#[test]
fn mcp_bind_failure_keeps_the_bridge_working_and_reports_the_error() {
    let mut fixture = Fixture::new();
    let occupied = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = occupied.local_addr().unwrap().to_string();
    fixture.start_with(&["--mcp-listen", &address], &[]);
    let mut sender = fixture.plugin("sender", "busy");
    let mut target = fixture.plugin("target", "busy");
    let sent = sender
        .ok(json!({"op":"send","to":"pi/target","body":"degraded MCP keeps local transport"}));
    assert_eq!(target.event("deliver")["message_id"], sent["message_id"]);
    let output = fixture.run(&["status", "--tools", "--json"]);
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        status["mcp_status"]
            .as_str()
            .is_some_and(|status| status.starts_with("error")),
        "MCP listener failure was not observable: {status}"
    );
}

#[test]
fn manager_status_reports_mesh_bind_failure_without_disabling_local_messaging() {
    let mut fixture = Fixture::with_private_binary();
    let occupied = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = occupied.local_addr().unwrap();
    super::mesh::configure_mesh(&fixture, &format!("[mesh]\nlisten='{address}'\n"));
    super::mesh::provision_root(&fixture, "fixture-host");
    fixture.start();
    let deadline = fixture.deadline(TIMEOUT);
    let mut control = manager(&fixture);
    let status = loop {
        let response = fixture.connect().ok(json!({"op":"status"}));
        if response["report"]["mesh"]["listener"].as_str().is_some_and(|listener| listener.starts_with("bind failed:")) {
            break control.request_ok(json!({"type":"status"}));
        }
        assert!(deadline.alive(), "listener failure never recorded: {response}");
        fixture.tick_within(&deadline);
    };
    assert_eq!(status["messaging"]["state"], "active", "{status}");
    assert!(status["messaging"]["error"].as_str().is_some_and(|error| error.starts_with("mesh listener bind failed:")), "{status}");
    let mut sender = fixture.plugin("sender", "busy");
    let mut target = fixture.plugin("target", "busy");
    let sent = sender.ok(json!({"op":"send","to":"pi/target","body":"local messaging still works"}));
    assert_eq!(target.event("deliver")["message_id"], sent["message_id"]);
}

#[test]
fn manager_status_distinguishes_missing_mesh_identity_from_local_only() {
    let mut fixture = Fixture::with_private_binary();
    super::mesh::configure_mesh(&fixture, "[mesh]\nlisten='127.0.0.1:0'\n");
    fixture.start();
    let deadline = fixture.deadline(TIMEOUT);
    while fixture.connect().ok(json!({"op":"status"}))["report"]["mesh"]["reason"] != "absent" {
        assert!(deadline.alive(), "missing identity not recorded");
        fixture.tick_within(&deadline);
    }
    // No identity and no relay is a healthy machine with the overall state
    // `localOnly` has; the mesh sub-state says the mesh is not running.
    let status = manager(&fixture).request_ok(json!({"type":"status"}));
    assert_eq!(status["messaging"]["state"], "localOnly", "{status}");
    assert_eq!(status["messaging"]["mesh_state"], "inactive", "{status}");
    assert!(status["messaging"].get("error").is_none(), "{status}");

    let mut local = Fixture::with_private_binary();
    local.config("[mesh]\nlisten='127.0.0.1:0'\n");
    local.start();
    let status = manager(&local).request_ok(json!({"type":"status"}));
    assert_eq!(status["messaging"]["state"], "localOnly", "{status}");
    assert_eq!(status["messaging"]["mesh_state"], "localOnly", "{status}");
    assert!(status["messaging"].get("error").is_none(), "{status}");
}

#[test]
fn an_unusable_bridge_configuration_leaves_the_manager_running_without_messaging() {
    let mut fixture = Fixture::new();
    fixture.config("remote_messages = 'sometimes'\n");
    fixture.spawn_serve(&[], &[]);
    let deadline = Instant::now() + TIMEOUT;
    while !fixture.log().contains("intercom unavailable") {
        assert!(
            Instant::now() < deadline,
            "serve did not report the unusable bridge: {}",
            fixture.log()
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(fixture.log().contains("remote_messages"), "{}", fixture.log());
    assert_eq!(manager(&fixture).request_ok(json!({"type":"status"}))["ok"], true);
    assert!(UnixStream::connect(&fixture.sock).is_err());
}

#[test]
fn shutdown_is_bounded_with_32_idle_notices_and_backpressured_nonreading_watchers() {
    let mut fixture = Fixture::new();
    fixture.start();
    let pid = fixture.daemon_pid();
    let _target = fixture.plugin("busy-target", "busy");
    let mut watchers = Vec::new();
    for index in 0..8 {
        let mut watcher = fixture.plugin(&format!("slow-{index}"), "busy");
        for _ in 0..4 {
            watcher.ok(json!({"op":"subscribe_idle","to":"pi/busy-target"}));
        }
        watchers.push(watcher);
    }
    let body = "x".repeat(900_000);
    for (index, watcher) in watchers.iter_mut().enumerate() {
        watcher.write(&json!({"id":format!("block-{index}"),"op":"send","to":format!("pi/slow-{index}"),"body":body}));
        // Backpressure barrier: the large delivery entered the socket.
        watcher.wait_incoming();
    }
    let mut control = manager(&fixture);
    fixture.release_lease();
    control.request_ok(json!({"type":"shutdown"}));
    fixture.wait_exit(
        pid,
        Duration::from_secs(4),
        "shutdown waited for slow-reader idle notice writes instead of cancelling them",
    );
    assert!(
        !fixture.sock.exists(),
        "bounded shutdown leaked the intercom listener"
    );
}

#[test]
fn reload_messaging_applies_changes_without_restarting_daemon() {
    let mut fixture = Fixture::with_private_binary();
    fixture.start();
    let pid_before = fixture.daemon_pid();

    let cfg_path = fixture.root.join("manager/config.json");
    let mut cfg_val: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
    cfg_val["messaging"]["name"] = json!("reloaded-node");
    std::fs::write(&cfg_path, serde_json::to_string_pretty(&cfg_val).unwrap()).unwrap();

    let mut control = manager(&fixture);
    let reloaded = control.request_ok(json!({"type":"reload_messaging"}));
    assert_eq!(reloaded["ok"], true, "{reloaded}");
    let status = control.request_ok(json!({"type":"status"}));
    assert_eq!(status["pid"], pid_before);
    assert_eq!(status["messaging"]["name"], "reloaded-node", "{status}");
}

/// `mesh status --json` of a running fixture daemon.
fn mesh_status(fixture: &Fixture) -> Value {
    let output = fixture.run(&["mesh", "status", "--json"]);
    assert_cli_ok(&output);
    serde_json::from_slice(&output.stdout).unwrap()
}

fn on_loopback(addr: &Value) -> bool {
    addr.as_str()
        .and_then(|addr| addr.parse::<std::net::SocketAddr>().ok())
        .is_some_and(|addr| addr.ip().is_loopback() && addr.port() != 7447)
}

/// A user's daemon with no `mesh.listen` binds `0.0.0.0:7447`, tells its
/// peers every address of the machine on that port, and they dial them. A
/// fixture daemon must not: on a developer's machine those addresses are the
/// live daemon. The test environment names its listen address instead
/// (`hermetic::MESH_LISTEN`), so it binds, advertises and is dialled on
/// loopback only, and sends no beacons.
#[test]
fn a_fixture_daemon_without_a_listen_address_stays_on_loopback() {
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    super::mesh::provision_root(&root, "rooty");
    super::mesh::join_from(&root, &leaf, "leaf");
    // Neither configuration names a listen address.
    super::mesh::configure_mesh(&root, "");
    root.start();
    let listening = super::mesh::wait_listening(&root);
    assert!(on_loopback(&json!(listening)), "the root listens on {listening}");
    assert!(on_loopback(&mesh_status(&root)["mesh"]["advertised_addrs"][0]), "{}", mesh_status(&root));
    super::mesh::configure_mesh(
        &leaf,
        &format!("[mesh]\n[[mesh.peers]]\naddress = '{listening}'\n"),
    );
    leaf.start();
    super::mesh::wait_peer_state(&leaf, "connected");
    super::mesh::wait_peer_state(&root, "connected");
    for fixture in [&root, &leaf] {
        // Once the two have told each other where they listen, each knows
        // an address to dial the other at.
        let deadline = fixture.deadline(TIMEOUT);
        let status = loop {
            let status = mesh_status(fixture);
            if status["peers"][0]["all_addrs"].as_array().is_some_and(|addrs| !addrs.is_empty()) {
                break status;
            }
            assert!(deadline.alive(), "no address recorded for the peer: {status}");
            fixture.tick_within(&deadline);
        };
        let mesh = &status["mesh"];
        assert_eq!(mesh["listen"], common::hermetic::MESH_LISTEN, "{status}");
        assert_eq!(mesh["lan_discovery"], "off", "{status}");
        let advertised = mesh["advertised_addrs"].as_array().unwrap();
        assert!(!advertised.is_empty() && advertised.iter().all(on_loopback), "{status}");
        for peer in status["peers"].as_array().unwrap() {
            let dialled = peer["address"].as_str().is_some_and(str::is_empty)
                || on_loopback(&peer["address"]);
            let known = peer["all_addrs"].as_array().unwrap();
            assert!(dialled && known.iter().all(|row| on_loopback(&row["addr"])), "{status}");
        }
    }
}

fn messaging(fixture: &Fixture) -> Value {
    manager(fixture).request_ok(json!({"type":"status"}))["messaging"].clone()
}

/// Waits until the manager's messaging status is `done`, stepping the
/// daemon clock at most `daemon_ms`.
fn wait_messaging_is(
    fixture: &Fixture,
    what: &str,
    daemon_ms: u64,
    done: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + RESPONSE_TIMEOUT;
    let mut stepped = 0;
    loop {
        let status = messaging(fixture);
        if done(&status) {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "messaging never {what} ({stepped}ms of daemon time stepped): {status}"
        );
        if stepped < daemon_ms {
            fixture.let_pass(250);
            stepped += 250;
        } else {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Waits until the manager reports messaging as `state` with the mesh
/// `mesh_state`, stepping the daemon clock at most `daemon_ms`.
fn wait_messaging(fixture: &Fixture, state: &str, mesh_state: &str, daemon_ms: u64) -> Value {
    wait_messaging_is(fixture, &format!("{state} with the mesh {mesh_state}"), daemon_ms, |status| {
        status["state"] == state && status["mesh_state"] == mesh_state
    })
}

fn manager_log(fixture: &Fixture) -> String {
    fs::read_to_string(fixture.root.join("manager/manager.log")).unwrap()
}

/// How often the log says that `device` lost its identity.
fn identity_lost(log: &str, device: &str) -> usize {
    let lost = format!("the mesh identity of device {device} is gone from ");
    log.lines().filter(|line| line.contains(&lost) && line.contains("must join it again")).count()
}

fn text(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// `mesh init`, `mesh leave` and `mesh import-root` run in a process of
/// their own and write the identity on disk; the running daemon's bridge
/// loaded its identity when it started. Each command asks the daemon to
/// reload messaging, so the change is in effect when the command returns:
/// no daemon time passes here, and the daemon is the same process throughout.
#[test]
fn mesh_init_leave_and_root_import_take_effect_in_the_running_daemon() {
    let mut fixture = Fixture::new();
    super::mesh::configure_mesh(&fixture, "[mesh]\nlisten='127.0.0.1:0'\n");
    fixture.start();
    let pid = fixture.daemon_pid();
    // No identity, no relay, no peers: the machine's sessions message each
    // other and the mesh is not running.
    wait_messaging(&fixture, "localOnly", "inactive", 0);

    assert_cli_ok(&fixture.run(&["mesh", "init", "--name", "rooty"]));
    wait_messaging(&fixture, "active", "active", 0);
    let created = mesh_status(&fixture)["mesh"].clone();
    assert_eq!(created["is_root"], true, "{created}");
    let listening = super::mesh::wait_listening(&fixture);
    assert!(TcpStream::connect(&listening).is_ok(), "nothing listens on {listening}");

    let passphrase = fixture.root.join("passphrase");
    fs::write(&passphrase, "a passphrase of some length\n").unwrap();
    let backup = fixture.root.join("root.backup");
    let files = [backup.to_str().unwrap(), "--passphrase-file", passphrase.to_str().unwrap()];
    assert_cli_ok(&fixture.run(&[&["mesh", "export-root"][..], &files[..]].concat()));

    assert_cli_ok(&fixture.run(&["mesh", "leave", "--yes", "--forget-root"]));
    let left = wait_messaging(&fixture, "localOnly", "inactive", 0);
    assert!(left.get("advertised_addrs").is_none(), "{left}");
    assert!(TcpStream::connect(&listening).is_err(), "the mesh it left still listens on {listening}");

    assert_cli_ok(&fixture.run(&[&["mesh", "import-root"][..], &files[..]].concat()));
    wait_messaging(&fixture, "active", "active", 0);
    let imported = mesh_status(&fixture)["mesh"].clone();
    assert_eq!(imported["is_root"], true, "{imported}");
    assert_eq!(imported["mesh_id"], created["mesh_id"], "{imported}");

    assert_eq!(fixture.daemon_pid(), pid, "the daemon was restarted");
}

/// A machine that joins a mesh from the command line is connected to it by
/// its running daemon, and one that leaves is disconnected, without either
/// daemon restarting.
#[test]
fn mesh_join_and_leave_connect_and_disconnect_the_running_daemon() {
    // The CLI stamps credentials with wall time, so the daemons' clocks start there.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis()
        .to_string();
    let clock = [("PI_FAMULUS_TEST_CLOCK_START_MS", now.as_str())];
    let mut root = Fixture::new();
    let mut leaf = Fixture::new();
    // The root and its invite exist before the root's daemon starts: the
    // commands under test are the ones run on the machine that joins.
    let root_home = pi_famulus::intercom::config::Config {
        state_dir: root.root.join("state"),
        local_only: true,
        ..Default::default()
    };
    let now_ms: u64 = now.parse().unwrap();
    fs::create_dir_all(&root_home.state_dir).unwrap();
    pi_famulus::intercom::mesh::commands::create(&root_home, Some("rooty"), now_ms).unwrap();
    let token = pi_famulus::intercom::mesh::commands::invite(&root_home, Some("1h"), false, now_ms)
        .unwrap()
        .stdout;
    super::mesh::configure_mesh(&root, "[mesh]\nlisten = '127.0.0.1:0'\n");
    root.start_with(&[], &clock);
    let listening = super::mesh::wait_listening(&root);

    super::mesh::configure_mesh(
        &leaf,
        &format!("[mesh]\nlisten = '127.0.0.1:0'\n[[mesh.peers]]\naddress = '{listening}'\n"),
    );
    leaf.start_with(&[], &clock);
    let (root_pid, leaf_pid) = (root.daemon_pid(), leaf.daemon_pid());
    // A peer is configured, so the identity it lacks is reported.
    let status = wait_messaging(&leaf, "inactive", "inactive", 0);
    assert_eq!(status["error"], "mesh identity is missing", "{status}");

    assert_cli_ok(&leaf.run(&["mesh", "join", &token, "--name", "leaf"]));
    let connected = |fixture: &Fixture| {
        let status = messaging(fixture);
        status["state"] == "active" && status["connected_peers"] == 1
    };
    let deadline = leaf.deadline(TIMEOUT);
    while !(connected(&leaf) && connected(&root)) {
        assert!(
            deadline.alive(),
            "the machine that joined is not connected: {} {}",
            messaging(&leaf),
            messaging(&root)
        );
        leaf.tick_within(&deadline);
        root.tick_within(&deadline);
    }

    let device = mesh_status(&leaf)["mesh"]["device_fp"].as_str().unwrap().to_string();
    assert!(!text(&leaf.run(&["mesh", "status"])).contains("left mesh:"));
    assert_cli_ok(&leaf.run(&["mesh", "leave", "--yes"]));
    // The log says who left the mesh, and that the daemon lost its identity.
    let log = manager_log(&leaf);
    let left: Vec<&str> = log.lines().filter(|line| line.contains("mesh leave (yes=true")).collect();
    let [left] = left[..] else { panic!("{log}") };
    assert!(left.contains(&device), "{left}");
    assert!(left.contains(&format!(" < {} ", std::process::id())), "the program that ran it: {left}");
    assert_eq!(identity_lost(&log, &device), 1, "{log}");
    // `mesh status` says why there is no identity, and where it went.
    let shown = text(&leaf.run(&["mesh", "status"]));
    assert!(shown.contains("left mesh:") && shown.contains("state/mesh-left-"), "{shown}");
    let status = wait_messaging(&leaf, "inactive", "inactive", 0);
    assert_eq!(status["error"], "mesh identity is missing", "{status}");
    assert_eq!(status["connected_peers"], 0, "{status}");
    wait_messaging_is(&root, "lost its peer", 2_000, |status| status["connected_peers"] == 0);
    assert_eq!((root.daemon_pid(), leaf.daemon_pid()), (root_pid, leaf_pid), "a daemon was restarted");
}

/// An identity written or removed by a process that does not tell the
/// daemon (the library calls here stand for it) is noticed by the bridge
/// itself, which looks at the identity files every 250 ms of daemon time.
#[test]
fn an_identity_changed_behind_the_daemon_is_noticed_within_a_poll() {
    let mut fixture = Fixture::new();
    super::mesh::configure_mesh(&fixture, "[mesh]\nlisten='127.0.0.1:0'\n");
    fixture.start();
    let pid = fixture.daemon_pid();
    wait_messaging(&fixture, "localOnly", "inactive", 0);

    super::mesh::provision_root(&fixture, "rooty");
    // Nothing told the daemon, and its clock has not moved.
    assert_eq!(messaging(&fixture)["mesh_state"], "inactive");
    // One poll: once its timer is armed, let it pass.
    super::mesh::wait_timer(&fixture, "intercom-mesh-stamp", 250);
    fixture.let_pass(250);
    wait_messaging(&fixture, "active", "active", 0);
    let listening = super::mesh::wait_listening(&fixture);

    let device = mesh_status(&fixture)["mesh"]["device_fp"].as_str().unwrap().to_string();
    assert_eq!(identity_lost(&manager_log(&fixture), &device), 0);
    fs::remove_dir_all(fixture.root.join("state/mesh")).unwrap();
    assert_eq!(messaging(&fixture)["mesh_state"], "active");
    super::mesh::wait_timer(&fixture, "intercom-mesh-stamp", 250);
    fixture.let_pass(250);
    wait_messaging(&fixture, "localOnly", "inactive", 0);
    assert!(TcpStream::connect(&listening).is_err(), "the mesh it left still listens on {listening}");
    let log = manager_log(&fixture);
    assert_eq!(identity_lost(&log, &device), 1, "{log}");
    assert_eq!(fixture.daemon_pid(), pid, "the daemon was restarted");
}

/// A manager that outlives its supervisor keeps its bridge. An identity
/// that changed meanwhile is loaded when a supervisor attaches again: the
/// bridge is restarted for it, before any daemon time passes, and the
/// manager is the same process.
#[test]
fn a_new_supervisor_finds_the_bridge_on_the_identity_now_on_disk() {
    let mut fixture = Fixture::new();
    super::mesh::configure_mesh(&fixture, "[mesh]\nlisten='127.0.0.1:0'\n");
    fixture.start();
    let pid = fixture.daemon_pid();
    wait_messaging(&fixture, "localOnly", "inactive", 0);
    // A client keeps the manager alive while nothing supervises it.
    let _client = manager(&fixture);
    fixture.release_lease();

    super::mesh::provision_root(&fixture, "rooty");
    assert_eq!(messaging(&fixture)["mesh_state"], "inactive");
    fixture.start();
    wait_messaging(&fixture, "active", "active", 0);

    fixture.release_lease();
    fs::remove_dir_all(fixture.root.join("state/mesh")).unwrap();
    assert_eq!(messaging(&fixture)["mesh_state"], "active");
    fixture.start();
    wait_messaging(&fixture, "localOnly", "inactive", 0);
    assert_eq!(fixture.daemon_pid(), pid, "the manager was restarted");
}
