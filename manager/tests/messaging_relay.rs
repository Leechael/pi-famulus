//! Black-box contracts for a daemon whose spawner went away and for the
//! reconnect control the extension drives.
#![cfg(unix)]

mod common;

use common::*;
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;

/// A real-time home whose manager config enables messaging.
fn messaging_home(name: &str, messaging: Value) -> Home {
    let home = Home::new_real(name);
    fs::set_permissions(&home.path, fs::Permissions::from_mode(0o700)).unwrap();
    let state = home.path.join("state");
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
    let mut messaging = messaging;
    messaging["enabled"] = json!(true);
    messaging["sock"] = json!(home.path.join("i.sock"));
    messaging["stateDir"] = json!(state);
    fs::write(
        home.path.join("config.json"),
        serde_json::to_vec(&json!({ "messaging": messaging })).unwrap(),
    )
    .unwrap();
    home
}

fn command(home: &Home) -> std::process::Command {
    let mut command = famulus_command(BIN);
    command
        .env_remove("PI_FAMULUS_NO_INTERCOM")
        .env("PI_FAMULUS_TEST_OWNER", test_owner())
        .env("HOME", &home.path)
        .env("XDG_CONFIG_HOME", home.path.join("config"))
        .env("HERDR_SOCKET_PATH", home.path.join("absent-herdr.sock"))
        .arg("--home")
        .arg(&home.path)
        .arg("daemon")
        .stdin(Stdio::null());
    command
}

fn status_conn(home: &Home) -> Conn {
    let mut conn = home.connect();
    conn.hello_ext("status-session");
    conn
}

/// The extension spawns the daemon with pipes it reads; when that pi exits
/// the peers vanish. The daemon must keep working and log to manager.log.
#[test]
fn contention_line_still_reaches_the_spawners_pipe() {
    // Nothing here is timed: under test-clock the first daemon's 5s idle
    // shutdown is on the manual clock and never fires.
    let home = Home::new("contention");
    let _first = home.start_daemon();
    // On real time a daemon with no connections exits after 5s; on a loaded
    // runner the second spawn can land after that and become the daemon
    // itself. A hello'd connection holds the first one.
    let _keepalive = status_conn(&home);
    let mut second = command(&home);
    second.env("PI_FAMULUS_NO_INTERCOM", "1");
    let output = second
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("pi-famulus already running"),
        "{output:?}"
    );
}

#[test]
fn reconnect_without_a_relay_is_refused_with_a_reason() {
    let cases = [
        ("disabled", json!({"enabled": false}), "E_INTERCOM_DISABLED"),
        ("local-only", json!({"localOnly": true}), "E_INTERCOM_DISABLED"),
    ];
    for (name, messaging, code) in cases {
        let home = messaging_home(name, json!({}));
        let mut config: Value = serde_json::from_slice(&fs::read(home.path.join("config.json")).unwrap()).unwrap();
        for (key, value) in messaging.as_object().unwrap() {
            config["messaging"][key] = value.clone();
        }
        fs::write(home.path.join("config.json"), serde_json::to_vec(&config).unwrap()).unwrap();
        let _daemon = home.adopt(command(&home).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
        let mut conn = status_conn(&home);
        let response = conn.request(json!({"type":"messaging_reconnect"}));
        assert_eq!(response["ok"], false, "{name}: {response}");
        assert_eq!(response["error"]["code"], code, "{name}: {response}");
        assert!(
            response["error"]["message"].as_str().is_some_and(|m| !m.is_empty()),
            "{name}: {response}"
        );
    }
}
