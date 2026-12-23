use super::*;
use std::net::TcpListener;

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
    use std::io::Read;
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
        let mut first = [0u8; 1];
        watcher
            .reader
            .read_exact(&mut first)
            .expect("backpressure barrier: large delivery entered socket");
        assert_eq!(first[0], b'{');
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
