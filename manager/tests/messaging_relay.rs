//! Black-box contracts for a daemon whose spawner went away, for the
//! reconnect control the extension drives, and for the bridge every home
//! runs (messaging has no on/off setting).
#![cfg(unix)]

mod common;

use common::*;
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;
use std::time::Duration;

fn command(home: &Home) -> std::process::Command {
    let mut command = famulus_command(BIN);
    command
        .env_remove("PI_FAMULUS_NO_INTERCOM")
        .env("PI_FAMULUS_TEST_OWNER", test_owner())
        .env("HOME", &home.path)
        .env("XDG_CONFIG_HOME", home.path.join("config"))
        .env("HERDR_SOCKET_PATH", home.path.join("absent-herdr.sock"))
        // The bridge's sockets for Claude Code stay in the test's home too.
        .env("PI_FAMULUS_TEST_CC_SOCKS_ROOT", &home.path)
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
        ("disabled", json!({}), &[("PI_FAMULUS_NO_INTERCOM", "1")][..], "E_INTERCOM_DISABLED"),
        ("no-mesh", json!({}), &[][..], "E_INTERCOM_DISABLED"),
        ("local-only", json!({"localOnly": true}), &[][..], "E_INTERCOM_DISABLED"),
    ];
    for (name, messaging, env, code) in cases {
        let home = bridge_home(name, messaging);
        let _daemon = start_daemon(&home, env);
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

// ---------------------------------------------------------------------------
// The bridge itself, as sessions on one machine use it
// ---------------------------------------------------------------------------

/// How long a bridge frame may take to arrive.
const FRAME_WAIT: Duration = Duration::from_secs(15);

/// A real-time home whose `messaging` object is `messaging` plus a socket and
/// a state directory inside the home. Nothing else is written.
fn bridge_home(name: &str, messaging: Value) -> Home {
    let home = Home::new_real(name);
    fs::set_permissions(&home.path, fs::Permissions::from_mode(0o700)).unwrap();
    let mut messaging = messaging;
    messaging["sock"] = json!(home.path.join("i.sock"));
    messaging["stateDir"] = json!(home.path.join("state"));
    fs::write(
        home.path.join("config.json"),
        serde_json::to_vec(&json!({ "messaging": messaging })).unwrap(),
    )
    .unwrap();
    home
}

/// The daemon of `home`, with `env` on top of [`command`]'s environment.
fn start_daemon(home: &Home, env: &[(&str, &str)]) -> DaemonChild {
    let mut command = command(home);
    command.envs(env.iter().copied());
    home.adopt(command.stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap())
}

/// A pi session's connection to the manager.
fn session(home: &Home, id: &str) -> Conn {
    let mut conn = home.connect();
    let hello = conn.hello_ext(id);
    assert_eq!(hello["ok"], true, "hello {id}: {hello}");
    conn
}

/// One messaging op, as the extension sends it over its manager connection.
fn intercom(conn: &mut Conn, op: Value) -> Value {
    conn.request(json!({"type":"intercom","op":op}))
}

fn register(conn: &mut Conn, id: &str, name: &str) -> Value {
    intercom(
        conn,
        json!({"op":"register","session":{"id":id,"name":name,"caps":["read_receipts","idle_state_v1"]}}),
    )
}

/// The next bridge frame of `kind` pushed to this session.
fn frame(conn: &mut Conn, kind: &str) -> Value {
    conn.wait_event(FRAME_WAIT, |event| event["event"] == "intercom" && event["frame"]["type"] == kind)
        .unwrap_or_else(|| panic!("no {kind} frame; events: {:?}", conn.events))["frame"]
        .clone()
}

fn listed(list: &Value, id: &str) -> bool {
    list["sessions"]
        .as_array()
        .is_some_and(|rows| rows.iter().any(|row| row["id"] == id))
}

/// One op over the bridge's own socket, the way the CLI and a webhook's
/// local adapter send it.
fn bridge_op(home: &Home, mut op: Value) -> Value {
    use std::io::{BufRead, BufReader, Write};
    let mut stream = std::os::unix::net::UnixStream::connect(home.path.join("i.sock"))
        .expect("connect to the bridge socket");
    stream.set_read_timeout(Some(FRAME_WAIT)).unwrap();
    op["id"] = json!("op");
    writeln!(stream, "{op}").unwrap();
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line).expect("a reply from the bridge");
        assert_ne!(read, 0, "the bridge closed the connection");
        let reply: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line}"));
        if reply["id"] == "op" {
            return reply;
        }
    }
}

/// The lifecycle every messaging change must keep: a home starts the bridge,
/// two sessions on the machine register, one sends, the other receives and
/// acknowledges. `localOnly` needs no mesh and no relay.
#[test]
fn two_local_sessions_exchange_a_message_through_the_bridge() {
    let home = bridge_home("lifecycle", json!({"localOnly": true}));
    let _daemon = start_daemon(&home, &[]);
    let mut alice = session(&home, "alice-session");
    let mut bob = session(&home, "bob-session");

    let registered = register(&mut alice, "alice-session", "alice");
    assert_eq!(registered["ok"], true, "{registered}");
    assert_eq!(registered["session_id"], "pi/alice-session", "{registered}");
    let registered = register(&mut bob, "bob-session", "bob");
    assert_eq!(registered["ok"], true, "{registered}");

    let list = intercom(&mut alice, json!({"op":"list"}));
    assert_eq!(list["ok"], true, "{list}");
    assert!(listed(&list, "pi/bob-session"), "bob missing from {list}");

    let sent = intercom(
        &mut alice,
        json!({"op":"send","to":"pi/bob-session","body":"ping","reply_to":"pi/alice-session"}),
    );
    assert_eq!(sent["status"], "delivered", "{sent}");
    let deliver = frame(&mut bob, "deliver");
    assert_eq!(deliver["body"], "ping", "{deliver}");
    assert_eq!(deliver["from"], "pi/alice-session", "{deliver}");
    assert_eq!(deliver["message_id"], sent["message_id"], "{deliver}");

    let read = intercom(
        &mut bob,
        json!({"op":"receipt","message_id":sent["message_id"],"status":"read"}),
    );
    assert_eq!(read["ok"], true, "{read}");
    let receipt = frame(&mut alice, "receipt");
    assert_eq!(receipt["status"], "read", "{receipt}");
    assert_eq!(receipt["from"], "pi/bob-session", "{receipt}");

    let status = alice.request_ok(json!({"type":"status"}));
    assert_eq!(status["messaging"]["state"], "localOnly", "{status}");
}

// ---------------------------------------------------------------------------
// Messaging has no on/off setting
// ---------------------------------------------------------------------------

/// A home that configures no socket uses the per-user default,
/// `$XDG_RUNTIME_DIR/pi-famulus/client.sock`. This is that directory for a
/// test's home, so the test never binds the socket other tests would.
fn runtime_dir(home: &Home) -> String {
    home.path.join("r").to_string_lossy().into_owned()
}

/// A real-time home with nothing in it: no `config.json`, no mesh identity.
fn empty_home(name: &str) -> Home {
    let home = Home::new_real(name);
    fs::set_permissions(&home.path, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!home.path.join("config.json").exists());
    home
}

#[test]
fn a_home_with_no_config_runs_the_bridge() {
    let home = empty_home("nocfg");
    let runtime = runtime_dir(&home);
    let _daemon = start_daemon(&home, &[("XDG_RUNTIME_DIR", &runtime)]);
    let mut alice = session(&home, "alice-session");

    let registered = register(&mut alice, "alice-session", "alice");
    assert_eq!(registered["ok"], true, "{registered}");
    assert_eq!(registered["session_id"], "pi/alice-session", "{registered}");
    let list = intercom(&mut alice, json!({"op":"list"}));
    assert_eq!(list["ok"], true, "{list}");
    assert!(listed(&list, "pi/alice-session"), "alice missing from {list}");

    // A second session of the same machine reaches the first one.
    let mut bob = session(&home, "bob-session");
    assert_eq!(register(&mut bob, "bob-session", "bob")["ok"], true);
    let sent = intercom(
        &mut bob,
        json!({"op":"send","to":"pi/alice-session","body":"hello","reply_to":"pi/bob-session"}),
    );
    assert_eq!(sent["status"], "delivered", "{sent}");
    assert_eq!(frame(&mut alice, "deliver")["body"], "hello");
}

#[test]
fn an_enabled_false_left_in_the_config_loads_and_turns_nothing_off() {
    let home = empty_home("off");
    fs::write(home.path.join("config.json"), r#"{"messaging":{"enabled":false}}"#).unwrap();
    let runtime = runtime_dir(&home);
    let _daemon = start_daemon(&home, &[("XDG_RUNTIME_DIR", &runtime)]);
    let mut alice = session(&home, "alice-session");

    let registered = register(&mut alice, "alice-session", "alice");
    assert_eq!(registered["ok"], true, "{registered}");
    let list = intercom(&mut alice, json!({"op":"list"}));
    assert_eq!(list["ok"], true, "{list}");
    assert!(listed(&list, "pi/alice-session"), "alice missing from {list}");
    // A config that did not load would be reported as a bridge that did not start.
    let status = alice.request_ok(json!({"type":"status"}));
    assert_ne!(status["messaging"]["state"], "unavailable", "{status}");
    // The file is the user's: the daemon leaves the key where it is.
    assert_eq!(
        fs::read_to_string(home.path.join("config.json")).unwrap(),
        r#"{"messaging":{"enabled":false}}"#
    );
}

/// The switch test harnesses use. It answers as it always has: a structured
/// `E_INTERCOM_DISABLED`, a manager that keeps working, and no bridge state.
#[test]
fn the_no_intercom_environment_switch_still_disables_the_bridge() {
    let home = empty_home("env");
    let runtime = runtime_dir(&home);
    let _daemon = start_daemon(
        &home,
        &[("XDG_RUNTIME_DIR", &runtime), ("PI_FAMULUS_NO_INTERCOM", "1")],
    );
    let mut alice = session(&home, "alice-session");

    let refused = register(&mut alice, "alice-session", "alice");
    assert_ne!(refused["ok"], true, "{refused}");
    assert_eq!(refused["error"]["code"], "E_INTERCOM_DISABLED", "{refused}");
    assert!(
        refused["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("disabled by PI_FAMULUS_NO_INTERCOM")),
        "{refused}"
    );
    let status = alice.request_ok(json!({"type":"status"}));
    assert_eq!(status["messaging"]["state"], "inactive", "{status}");
    assert!(status["messaging"]["error"].as_str().unwrap_or("").is_empty(), "{status}");
    assert!(!home.path.join("r").exists(), "a disabled bridge bound its socket");
    assert!(!home.path.join("messaging").exists(), "a disabled bridge wrote state");
}

#[test]
fn config_get_and_set_refuse_the_removed_enabled_key() {
    let home = empty_home("cfgkey");
    for args in [
        &["config", "set", "messaging.enabled", "true"][..],
        &["config", "set", "messaging.enabled", "false"],
        &["config", "get", "messaging.enabled"],
    ] {
        let out = run_cli(&home.path, args, Duration::from_secs(15));
        assert_eq!(out.status.code(), Some(1), "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains("messaging.enabled was removed") && out.stderr.contains("always on"),
            "{args:?}: {}",
            out.stderr
        );
        // A key left in the file does the same for `true` and for `false`.
        assert!(out.stderr.contains("ignored whatever its value"), "{args:?}: {}", out.stderr);
        assert!(!out.stderr.contains("false is"), "{args:?}: {}", out.stderr);
        assert!(out.stdout.is_empty(), "{args:?}: {}", out.stdout);
    }
    assert!(!home.path.join("config.json").exists(), "a refused set wrote config.json");
    // The key is gone from what the CLI says it supports.
    let out = run_cli(&home.path, &["config", "get", "no-such-key"], Duration::from_secs(15));
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stderr.contains("supported: max-load, mesh.listen"), "{}", out.stderr);
    assert!(!out.stderr.contains("messaging.enabled"), "{}", out.stderr);
}

/// What tells a user that an `enabled` they once wrote does nothing now:
/// `doctor`, and the bridge's own status report. Each says the same for
/// `false` as for `true`.
#[test]
fn doctor_and_status_report_an_enabled_key_left_in_the_config() {
    let warnings = |out: &CliOut| -> Vec<String> {
        out.stdout
            .lines()
            .filter(|line| line.starts_with("warn  messaging config: \"enabled\""))
            .map(str::to_owned)
            .collect()
    };

    // Nothing to report without the key.
    let clean = bridge_home("left0", json!({}));
    let out = run_cli(&clean.path, &["doctor"], Duration::from_secs(15));
    assert_eq!(out.status.code(), Some(0), "{}", out.stdout);
    assert!(warnings(&out).is_empty(), "{}", out.stdout);
    assert!(!out.stdout.contains("eventLogSize"), "{}", out.stdout);
    assert!(out.stdout.contains("ok    messaging config: "), "{}", out.stdout);

    // Neither value is a switch and neither changes another setting, so
    // there is one warning and one status key for both.
    let mut worded = Vec::new();
    for (name, value) in [("left1", false), ("left2", true)] {
        let home = bridge_home(name, json!({"enabled": value}));
        let out = run_cli(&home.path, &["doctor"], Duration::from_secs(15));
        assert_eq!(out.status.code(), Some(0), "{}", out.stdout);
        let warned = warnings(&out);
        assert_eq!(warned.len(), 1, "enabled={value}: {}", out.stdout);
        let line = &warned[0];
        assert!(
            line.contains("is set and ignored")
                && line.contains("messaging is always on")
                && line.contains("remove the key"),
            "enabled={value}: {line}"
        );
        // The setting for messaging on this machine only is named for
        // whoever wants it. Nothing applies it.
        assert!(line.contains("\"localOnly\": true"), "enabled={value}: {line}");
        assert!(!line.contains("treated as"), "enabled={value}: {line}");
        assert!(!out.stdout.contains("effective_enabled"), "{}", out.stdout);
        worded.push(warned);

        let _daemon = start_daemon(&home, &[]);
        let mut alice = session(&home, "alice-session");
        assert_eq!(register(&mut alice, "alice-session", "alice")["ok"], true);
        let out = run_cli(&home.path, &["status", "--tools", "--json"], Duration::from_secs(15));
        assert!(out.status.success(), "{}{}", out.stdout, out.stderr);
        let report: Value = serde_json::from_str(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", out.stdout));
        assert_eq!(report["legacyEnabledIgnored"], true, "enabled={value}: {report}");
        assert!(report.get("legacyEnabledFalseAsLocalOnly").is_none(), "enabled={value}: {report}");
    }
    assert_eq!(worded[0], worded[1], "doctor words false and true differently");

    let clean_daemon = start_daemon(&clean, &[]);
    let mut alice = session(&clean, "alice-session");
    assert_eq!(register(&mut alice, "alice-session", "alice")["ok"], true);
    let out = run_cli(&clean.path, &["status", "--tools", "--json"], Duration::from_secs(15));
    assert!(out.status.success(), "{}{}", out.stdout, out.stderr);
    let report: Value = serde_json::from_str(&out.stdout).unwrap();
    assert!(report.get("legacyEnabledIgnored").is_none(), "{report}");
    assert!(report.get("legacyEventLogSizeIgnored").is_none(), "{report}");
    drop(clean_daemon);
}

/// The daemon log says it too, once, when the bridge starts: one line that
/// reads the same for `false` as for `true`.
#[test]
fn the_bridge_logs_an_enabled_key_left_in_the_config_the_same_for_either_value() {
    for (name, value) in [("log0", false), ("log1", true)] {
        let home = bridge_home(name, json!({"enabled": value}));
        let _daemon = start_daemon(&home, &[]);
        let mut alice = session(&home, "alice-session");
        assert_eq!(register(&mut alice, "alice-session", "alice")["ok"], true);
        let log = poll_until(Duration::from_secs(10), || {
            let log = fs::read_to_string(home.path.join("manager.log")).unwrap_or_default();
            log.contains("messaging.enabled").then_some(log)
        })
        .unwrap_or_else(|| panic!("enabled={value}: nothing about messaging.enabled in manager.log"));
        let lines: Vec<&str> = log.lines().filter(|line| line.contains("messaging.enabled")).collect();
        assert_eq!(lines.len(), 1, "enabled={value}: {log}");
        assert!(
            lines[0].contains("intercom: messaging.enabled ignored: messaging is always on"),
            "enabled={value}: {}",
            lines[0]
        );
    }
}

// ---------------------------------------------------------------------------
// `pi-famulus message <id>`
// ---------------------------------------------------------------------------

/// `send` prints the id of the message it sent. `message <id>` asks the
/// daemon what became of that message since: the latest delivery status it
/// has recorded.
#[test]
fn message_prints_the_latest_delivery_status_of_a_sent_message() {
    let home = bridge_home("msgstat", json!({"localOnly": true}));
    let _daemon = start_daemon(&home, &[]);
    let mut bob = session(&home, "bob-session");
    assert_eq!(register(&mut bob, "bob-session", "bob")["ok"], true);

    let out = run_cli(&home.path, &["send", "pi/bob-session", "ping"], Duration::from_secs(15));
    assert!(out.status.success(), "{}{}", out.stdout, out.stderr);
    let (id, status) = out
        .stdout
        .trim_end()
        .split_once(' ')
        .unwrap_or_else(|| panic!("send printed {:?}", out.stdout));
    assert_eq!(status, "delivered", "{}", out.stdout);
    let deliver = frame(&mut bob, "deliver");
    assert_eq!(deliver["message_id"], id, "{deliver}");

    let out = run_cli(&home.path, &["message", id], Duration::from_secs(15));
    assert!(out.status.success(), "{}{}", out.stdout, out.stderr);
    assert_eq!(out.stdout, format!("{id} delivered\n"), "{}", out.stderr);

    let read = intercom(&mut bob, json!({"op":"receipt","message_id":id,"status":"read"}));
    assert_eq!(read["ok"], true, "{read}");
    let out = run_cli(&home.path, &["message", id], Duration::from_secs(15));
    assert!(out.status.success(), "{}{}", out.stdout, out.stderr);
    assert_eq!(out.stdout, format!("{id} read\n"), "{}", out.stderr);

    // An id the daemon has no record of is an error, not a status.
    let out = run_cli(&home.path, &["message", "no-such-message"], Duration::from_secs(15));
    assert_eq!(out.status.code(), Some(1), "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.is_empty(), "{}", out.stdout);
    assert!(
        out.stderr.contains("unknown message id \"no-such-message\""),
        "{}",
        out.stderr
    );
}

/// Most statuses live in the daemon's memory and go with it. A message
/// that a webhook endpoint posts into a session is recorded in the endpoint
/// ledger on disk instead, so `message <id>` still answers for it after the
/// daemon restarts, when the status of an ordinary message is gone.
#[test]
fn message_still_answers_for_a_webhook_message_after_the_daemon_restarts() {
    const SECRET: &str = "status-after-restart-test-secret";
    let home = bridge_home(
        "msgdisk",
        json!({
            "localOnly": true,
            "endpoints": [{"name": "alerts", "url": "http://127.0.0.1:9/hook", "secret": SECRET}],
        }),
    );
    let mut daemon = start_daemon(&home, &[]);
    let mut bob = session(&home, "bob-session");
    assert_eq!(register(&mut bob, "bob-session", "bob")["ok"], true);

    // An ordinary message, for contrast.
    let out = run_cli(&home.path, &["send", "pi/bob-session", "ping"], Duration::from_secs(15));
    assert!(out.status.success(), "{}{}", out.stdout, out.stderr);
    let ordinary = out.stdout.split_whitespace().next().expect("a message id").to_string();
    assert_eq!(frame(&mut bob, "deliver")["message_id"], ordinary.as_str());

    // The webhook's adapter posts into the session over the bridge socket.
    let posted = bridge_op(
        &home,
        json!({"op":"endpoint_ingress","endpoint":"webhook/alerts","secret":SECRET,
            "to":"pi/bob-session","body":"disk is full"}),
    );
    assert_eq!(posted["ok"], true, "{posted}");
    assert_eq!(posted["status"], "delivered", "{posted}");
    let id = posted["message_id"].as_str().expect("a message id").to_string();
    let deliver = bob
        .wait_event(FRAME_WAIT, |event| {
            event["event"] == "intercom" && event["frame"]["message_id"] == id.as_str()
        })
        .unwrap_or_else(|| panic!("the post never reached the session: {:?}", bob.events))["frame"]
        .clone();
    assert_eq!(deliver["body"], "disk is full", "{deliver}");
    let read = intercom(&mut bob, json!({"op":"receipt","message_id":id,"status":"read"}));
    assert_eq!(read["ok"], true, "{read}");

    let answer = format!("{id} read last_hop=unencrypted\n");
    let out = run_cli(&home.path, &["message", &id], Duration::from_secs(15));
    assert!(out.status.success(), "{}{}", out.stdout, out.stderr);
    assert_eq!(out.stdout, answer, "{}", out.stderr);
    let out = run_cli(&home.path, &["message", &ordinary], Duration::from_secs(15));
    assert!(out.status.success(), "{}{}", out.stdout, out.stderr);

    // The daemon stops and a new one starts on the same home.
    drop(bob);
    let out = run_cli(&home.path, &["shutdown"], Duration::from_secs(15));
    assert!(out.status.success(), "{}{}", out.stdout, out.stderr);
    assert!(
        wait_child(&mut daemon, Duration::from_secs(20)).is_some(),
        "the daemon did not stop"
    );
    let _daemon = start_daemon(&home, &[]);
    let mut bob = session(&home, "bob-session");
    assert_eq!(register(&mut bob, "bob-session", "bob")["ok"], true);

    let out = run_cli(&home.path, &["message", &id], Duration::from_secs(15));
    assert!(out.status.success(), "{}{}", out.stdout, out.stderr);
    assert_eq!(out.stdout, answer, "{}", out.stderr);
    let out = run_cli(&home.path, &["message", &ordinary], Duration::from_secs(15));
    assert_eq!(out.status.code(), Some(1), "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("unknown message id"), "{}", out.stderr);
}

// ---------------------------------------------------------------------------
// Keys left over from earlier versions
// ---------------------------------------------------------------------------

/// A `config.json` written for an earlier version can carry every key that
/// has lost its meaning since. The `messaging` object refuses unknown keys,
/// so each of them has to stay accepted: the file loads, the bridge runs on
/// it, two sessions exchange a message and a receipt, and `doctor` and the
/// bridge's status report say what was left. Nothing rewrites the file.
#[test]
fn a_config_with_every_leftover_key_loads_runs_the_bridge_and_is_reported() {
    let home = bridge_home(
        "leftall",
        json!({
            "enabled": true,
            "server": "https://relay.invalid",
            "token": "old-token",
            "tlsInsecure": true,
            "eventLogSize": 64,
        }),
    );
    let written = fs::read_to_string(home.path.join("config.json")).unwrap();
    let _daemon = start_daemon(&home, &[]);
    let mut alice = current_session(&home, "alice-session");
    let mut bob = current_session(&home, "bob-session");
    assert_eq!(register(&mut alice, "alice-session", "alice")["ok"], true);
    assert_eq!(register(&mut bob, "bob-session", "bob")["ok"], true);

    let sent = intercom(
        &mut alice,
        json!({"op":"send","to":"pi/bob-session","body":"ping","reply_to":"pi/alice-session"}),
    );
    assert_eq!(sent["status"], "delivered", "{sent}");
    let deliver = frame(&mut bob, "deliver");
    assert_eq!(deliver["body"], "ping", "{deliver}");
    assert_eq!(deliver["message_id"], sent["message_id"], "{deliver}");
    let read = intercom(
        &mut bob,
        json!({"op":"receipt","message_id":sent["message_id"],"status":"read"}),
    );
    assert_eq!(read["ok"], true, "{read}");
    let receipt = frame(&mut alice, "receipt");
    assert_eq!(receipt["status"], "read", "{receipt}");
    assert_eq!(receipt["message_id"], sent["message_id"], "{receipt}");

    let out = doctor(&home);
    assert_eq!(out.status.code(), Some(0), "{}", out.stdout);
    assert!(out.stdout.contains("ok    messaging config: "), "{}", out.stdout);
    for key in ["enabled", "eventLogSize"] {
        let warning = format!("warn  messaging config: \"{key}\"");
        assert!(
            out.stdout
                .lines()
                .any(|line| line.starts_with(&warning) && line.contains("ignored")),
            "{key}: {}",
            out.stdout
        );
    }

    let out = run_cli(&home.path, &["status", "--tools", "--json"], Duration::from_secs(15));
    assert!(out.status.success(), "{}{}", out.stdout, out.stderr);
    let report: Value = serde_json::from_str(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", out.stdout));
    assert_eq!(report["legacyRelayIgnored"], json!(["server", "token", "tlsInsecure"]), "{report}");
    assert_eq!(report["legacyEnabledIgnored"], true, "{report}");
    assert_eq!(report["legacyEventLogSizeIgnored"], true, "{report}");

    assert_eq!(fs::read_to_string(home.path.join("config.json")).unwrap(), written);
}

/// The bridge keeps its state (the MCP token, the mesh keys) in
/// `<home>/messaging`. A home that never had one gets it readable by its
/// owner only, before anything is written into it.
#[test]
fn a_fresh_home_gets_an_owner_only_messaging_state_directory() {
    let home = empty_home("stdir");
    let state = home.path.join("messaging");
    assert!(!state.exists());
    let runtime = runtime_dir(&home);
    let _daemon = start_daemon(&home, &[("XDG_RUNTIME_DIR", &runtime)]);
    let mut alice = session(&home, "alice-session");
    assert_eq!(register(&mut alice, "alice-session", "alice")["ok"], true);

    let mode = fs::metadata(&state)
        .unwrap_or_else(|e| panic!("{}: {e}", state.display()))
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o700, "{} has mode {mode:o}", state.display());
}

// ---------------------------------------------------------------------------
// A machine with no mesh identity
// ---------------------------------------------------------------------------

/// A pi session connected the way the extension connects it: it announces
/// the protocol the manager speaks, so `doctor` has no remark about it.
fn current_session(home: &Home, id: &str) -> Conn {
    let protocol = home.connect().hello_cli()["protocol"].clone();
    assert!(protocol.is_u64(), "the manager did not say which protocol it speaks");
    let mut conn = home.connect();
    let hello = conn.request(json!({
        "type":"hello","client_kind":"extension","session_id":id,
        "pi_pid":std::process::id(),"protocol":protocol,
    }));
    assert_eq!(hello["ok"], true, "hello {id}: {hello}");
    conn
}

/// `pi-famulus status --json`: the `messaging` object the extension's footer,
/// `/famulus` and `top` read, and the `network` object behind `mesh status`.
fn status_json(home: &Home) -> Value {
    let out = run_cli(&home.path, &["status", "--json"], Duration::from_secs(15));
    assert!(out.status.success(), "{}{}", out.stdout, out.stderr);
    serde_json::from_str(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", out.stdout))
}

fn doctor(home: &Home) -> CliOut {
    run_cli(&home.path, &["doctor"], Duration::from_secs(15))
}

/// The premise of a bridge in every home: with no `config.json` at all (no
/// `localOnly`, no mesh identity, no relay) two sessions on the machine
/// exchange a message and the sender gets its receipt.
#[test]
fn two_sessions_of_a_home_with_no_config_exchange_a_message_and_a_receipt() {
    let home = empty_home("nocfg2");
    let runtime = runtime_dir(&home);
    let _daemon = start_daemon(&home, &[("XDG_RUNTIME_DIR", &runtime)]);
    let mut alice = session(&home, "alice-session");
    let mut bob = session(&home, "bob-session");

    let registered = register(&mut alice, "alice-session", "alice");
    assert_eq!(registered["ok"], true, "{registered}");
    assert_eq!(registered["session_id"], "pi/alice-session", "{registered}");
    let registered = register(&mut bob, "bob-session", "bob");
    assert_eq!(registered["ok"], true, "{registered}");
    let list = intercom(&mut alice, json!({"op":"list"}));
    assert_eq!(list["ok"], true, "{list}");
    assert!(listed(&list, "pi/bob-session"), "bob missing from {list}");

    let sent = intercom(
        &mut alice,
        json!({"op":"send","to":"pi/bob-session","body":"ping","reply_to":"pi/alice-session"}),
    );
    assert_eq!(sent["status"], "delivered", "{sent}");
    let deliver = frame(&mut bob, "deliver");
    assert_eq!(deliver["body"], "ping", "{deliver}");
    assert_eq!(deliver["from"], "pi/alice-session", "{deliver}");
    assert_eq!(deliver["message_id"], sent["message_id"], "{deliver}");

    let read = intercom(
        &mut bob,
        json!({"op":"receipt","message_id":sent["message_id"],"status":"read"}),
    );
    assert_eq!(read["ok"], true, "{read}");
    let receipt = frame(&mut alice, "receipt");
    assert_eq!(receipt["status"], "read", "{receipt}");
    assert_eq!(receipt["from"], "pi/bob-session", "{receipt}");
    assert_eq!(receipt["message_id"], sent["message_id"], "{receipt}");
    assert!(!home.path.join("config.json").exists());
}

/// No mesh identity and no relay is a normal machine: its sessions message
/// each other, so nothing reports an error. The overall state is the one
/// `localOnly` has; the mesh itself is reported as not running.
#[test]
fn a_machine_with_no_mesh_identity_and_no_relay_is_local_only_and_healthy() {
    let home = empty_home("local");
    // With no manager running the CLI describes the machine from disk, and
    // calls the missing identity no error there either.
    let out = run_cli(&home.path, &["mesh", "status"], Duration::from_secs(15));
    assert!(out.status.success(), "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("mesh:     inactive"), "{}", out.stdout);
    assert!(!out.stdout.contains("err"), "{}", out.stdout);

    let runtime = runtime_dir(&home);
    let _daemon = start_daemon(&home, &[("XDG_RUNTIME_DIR", &runtime)]);
    let mut alice = current_session(&home, "alice-session");
    assert_eq!(register(&mut alice, "alice-session", "alice")["ok"], true);

    let status = status_json(&home);
    let messaging = &status["messaging"];
    assert_eq!(messaging["state"], "localOnly", "{messaging}");
    assert!(messaging.get("error").is_none(), "{messaging}");
    assert_eq!(messaging["mesh_state"], "inactive", "{messaging}");
    assert_eq!(messaging["relay_state"], "off", "{messaging}");
    assert_eq!(messaging["connected_peers"], 0, "{messaging}");
    let network = &status["network"];
    assert_eq!(network["enabled"], true, "{network}");
    assert_eq!(network["state"], "localOnly", "{network}");
    // `local_only` is the setting, which this machine does not have.
    assert_eq!(network["local_only"], false, "{network}");
    assert!(network.get("error").is_none(), "{network}");
    assert_eq!(network["mesh"]["state"], "inactive", "{network}");
    assert!(network["mesh"].get("reason").is_none(), "{network}");
    assert!(network.get("relay").is_none(), "{network}");

    let out = doctor(&home);
    assert_eq!(out.status.code(), Some(0), "{}", out.stdout);
    assert!(!out.stdout.contains("FAIL"), "{}", out.stdout);
    let bridge = out
        .stdout
        .lines()
        .find(|line| line.starts_with("ok    messaging bridge: "))
        .unwrap_or_else(|| panic!("no messaging bridge line: {}", out.stdout));
    assert!(bridge.contains("sessions on this machine can message each other"), "{bridge}");
    assert!(bridge.contains("pi-famulus mesh init") && bridge.contains("mesh join"), "{bridge}");

    // The text commands call nothing an error either.
    let out = run_cli(&home.path, &["status"], Duration::from_secs(15));
    assert!(out.status.success(), "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("mesh:     inactive"), "{}", out.stdout);
    assert!(!out.stdout.contains("err"), "{}", out.stdout);
    let out = run_cli(&home.path, &["mesh", "status"], Duration::from_secs(15));
    assert!(out.status.success(), "{}{}", out.stdout, out.stderr);
    assert!(out.stdout.contains("mesh:     inactive"), "{}", out.stdout);
    assert!(!out.stdout.contains("err"), "{}", out.stdout);
}

/// A relay cannot work without a credential: configuring one on a machine
/// with no mesh identity stays a reported problem.
#[test]
fn a_relay_configured_without_a_mesh_identity_is_still_a_problem() {
    let home = bridge_home(
        "relayid",
        json!({"relay": {"url": "wss://127.0.0.1:1/relay/v1", "key": "ab".repeat(32)}}),
    );
    let _daemon = start_daemon(&home, &[]);
    let mut alice = current_session(&home, "alice-session");
    assert_eq!(register(&mut alice, "alice-session", "alice")["ok"], true);

    let status = status_json(&home);
    let messaging = &status["messaging"];
    assert_eq!(messaging["error"], "mesh identity is missing", "{messaging}");
    assert_eq!(messaging["state"], "inactive", "{messaging}");
    let network = &status["network"];
    assert_eq!(network["error"], "mesh identity is missing", "{network}");
    assert_eq!(network["state"], "inactive", "{network}");
    assert_eq!(network["mesh"]["reason"], "absent", "{network}");

    let out = doctor(&home);
    assert_eq!(out.status.code(), Some(1), "{}", out.stdout);
    assert!(
        out.stdout.contains("FAIL  messaging bridge: mesh identity is missing"),
        "{}",
        out.stdout
    );
    assert!(!out.stdout.contains("ok    messaging bridge"), "{}", out.stdout);
}

/// Whoever wrote peers into the config meant to be in a mesh, and peers
/// cannot be dialled without a credential: that stays a reported problem too.
#[test]
fn mesh_peers_configured_without_a_mesh_identity_are_still_a_problem() {
    let home = bridge_home(
        "peersid",
        json!({"mesh": {"peers": [{"address": "127.0.0.1:1"}]}}),
    );
    let _daemon = start_daemon(&home, &[]);
    let mut alice = current_session(&home, "alice-session");
    assert_eq!(register(&mut alice, "alice-session", "alice")["ok"], true);

    let status = status_json(&home);
    let messaging = &status["messaging"];
    assert_eq!(messaging["error"], "mesh identity is missing", "{messaging}");
    assert_eq!(messaging["state"], "inactive", "{messaging}");
    let network = &status["network"];
    assert_eq!(network["error"], "mesh identity is missing", "{network}");
    assert_eq!(network["state"], "inactive", "{network}");
    assert_eq!(network["mesh"]["reason"], "absent", "{network}");

    let out = doctor(&home);
    assert_eq!(out.status.code(), Some(1), "{}", out.stdout);
    assert!(
        out.stdout.contains("FAIL  messaging bridge: mesh identity is missing"),
        "{}",
        out.stdout
    );
    assert!(!out.stdout.contains("ok    messaging bridge"), "{}", out.stdout);
}

/// An identity that is there and cannot be used stays a failure.
#[test]
fn a_corrupt_mesh_identity_is_still_a_failure() {
    let home = bridge_home("corrupt", json!({}));
    let out = run_cli(&home.path, &["mesh", "init", "--name", "broken"], Duration::from_secs(15));
    assert!(out.status.success(), "{}{}", out.stdout, out.stderr);
    let membership = home.path.join("state/mesh/mesh-membership.bin");
    assert!(membership.exists(), "mesh init wrote no membership");
    fs::write(&membership, b"not a credential").unwrap();
    let _daemon = start_daemon(&home, &[]);
    let mut alice = current_session(&home, "alice-session");
    assert_eq!(register(&mut alice, "alice-session", "alice")["ok"], true);

    let status = status_json(&home);
    let messaging = &status["messaging"];
    assert_eq!(messaging["state"], "unavailable", "{messaging}");
    assert!(
        messaging["error"]
            .as_str()
            .is_some_and(|error| error.starts_with("mesh identity unavailable: ")),
        "{messaging}"
    );
    assert_eq!(status["network"]["state"], "unavailable", "{status}");

    let out = doctor(&home);
    assert_eq!(out.status.code(), Some(1), "{}", out.stdout);
    assert!(
        out.stdout.contains("FAIL  messaging bridge: mesh identity unavailable: "),
        "{}",
        out.stdout
    );
    assert!(!out.stdout.contains("ok    messaging bridge"), "{}", out.stdout);
}

// ---------------------------------------------------------------------------
// One bridge per user
// ---------------------------------------------------------------------------

const BRIDGE_ELSEWHERE: &str = "another pi-famulus home of this user runs the messaging bridge";

/// Homes that configure no socket share the per-user default socket, and one
/// daemon holds it. A second home's daemon is not broken: its bridge is off
/// on purpose, says why, and starts by itself once the first daemon is gone.
#[test]
fn a_second_home_waits_for_the_bridge_and_gets_it_when_the_first_home_stops() {
    let first = empty_home("home1");
    let second = empty_home("home2");
    // One per-user runtime directory for both homes, as on a real machine.
    let runtime = runtime_dir(&first);
    let _first_daemon = start_daemon(&first, &[("XDG_RUNTIME_DIR", &runtime)]);
    let mut one = current_session(&first, "one-session");
    assert_eq!(register(&mut one, "one-session", "one")["ok"], true);

    let _second_daemon = start_daemon(&second, &[("XDG_RUNTIME_DIR", &runtime)]);
    let mut two = current_session(&second, "two-session");
    let refused = register(&mut two, "two-session", "two");
    assert_ne!(refused["ok"], true, "{refused}");
    assert_eq!(refused["error"]["code"], "E_INTERCOM_DISABLED", "{refused}");
    assert!(
        refused["error"]["message"].as_str().is_some_and(|m| m.contains(BRIDGE_ELSEWHERE)),
        "{refused}"
    );
    let status = status_json(&second);
    assert_eq!(status["messaging"]["state"], "inactive", "{status}");
    assert!(
        status["messaging"]["error"].as_str().is_some_and(|e| e.contains(BRIDGE_ELSEWHERE)),
        "{status}"
    );
    assert_eq!(status["network"]["enabled"], false, "{status}");
    let out = doctor(&second);
    assert_eq!(out.status.code(), Some(0), "{}", out.stdout);
    assert!(!out.stdout.contains("FAIL"), "{}", out.stdout);
    assert!(
        out.stdout
            .lines()
            .any(|line| line.starts_with("warn  messaging bridge: ") && line.contains(BRIDGE_ELSEWHERE)),
        "{}",
        out.stdout
    );
    // The home that has the bridge is not disturbed.
    assert_eq!(intercom(&mut one, json!({"op":"list"}))["ok"], true);

    // The first home's daemon stops. Nothing reloads the second one: its
    // session keeps asking, as the extension does every few seconds.
    drop(one);
    let out = run_cli(&first.path, &["shutdown"], Duration::from_secs(15));
    assert!(out.status.success(), "{}{}", out.stdout, out.stderr);
    let registered = poll_until(Duration::from_secs(20), || {
        let answer = register(&mut two, "two-session", "two");
        (answer["ok"] == true).then_some(answer)
    })
    .expect("the second home never got the bridge");
    assert_eq!(registered["session_id"], "pi/two-session", "{registered}");
    let mut three = current_session(&second, "three-session");
    assert_eq!(register(&mut three, "three-session", "three")["ok"], true);
    let sent = intercom(
        &mut two,
        json!({"op":"send","to":"pi/three-session","body":"hello","reply_to":"pi/two-session"}),
    );
    assert_eq!(sent["status"], "delivered", "{sent}");
    assert_eq!(frame(&mut three, "deliver")["body"], "hello");
    let status = status_json(&second);
    assert_eq!(status["messaging"]["state"], "localOnly", "{status}");
    assert!(status["messaging"].get("error").is_none(), "{status}");
}

/// Only the per-user default socket is shared on purpose. A socket the config
/// names and that something else already listens on is a failure, as before.
#[test]
fn a_configured_socket_that_is_in_use_is_still_a_failure() {
    let first = bridge_home("sock1", json!({}));
    let _first_daemon = start_daemon(&first, &[]);
    let mut one = current_session(&first, "one-session");
    assert_eq!(register(&mut one, "one-session", "one")["ok"], true);

    let second = empty_home("sock2");
    fs::write(
        second.path.join("config.json"),
        json!({"messaging": {"sock": first.path.join("i.sock"), "stateDir": second.path.join("state")}})
            .to_string(),
    )
    .unwrap();
    let _second_daemon = start_daemon(&second, &[]);
    let mut two = current_session(&second, "two-session");
    let refused = register(&mut two, "two-session", "two");
    assert_eq!(refused["error"]["code"], "E_INTERCOM_UNAVAILABLE", "{refused}");
    assert!(
        refused["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("intercom socket already in use")),
        "{refused}"
    );
    let status = status_json(&second);
    assert_eq!(status["messaging"]["state"], "unavailable", "{status}");
    let out = doctor(&second);
    assert_eq!(out.status.code(), Some(1), "{}", out.stdout);
    assert!(
        out.stdout.contains("FAIL  messaging bridge: intercom socket already in use"),
        "{}",
        out.stdout
    );
}

// ---------------------------------------------------------------------------
// `pi-famulus mesh reconnect` when there is nothing it can reconnect
// ---------------------------------------------------------------------------

/// `pi-famulus mesh reconnect` in `home`. The home and the runtime directory
/// are the test's, as they are for its daemon: the command never looks at
/// this machine's own bridge.
fn mesh_reconnect(home: &Home, runtime: &str) -> CliOut {
    let dir = home.path.to_string_lossy().into_owned();
    run_cli_env(
        &home.path,
        &["mesh", "reconnect"],
        Duration::from_secs(15),
        &[("HOME", &dir), ("XDG_RUNTIME_DIR", runtime)],
    )
}

/// What the command printed and how it ended.
fn outcome(out: &CliOut) -> (Option<i32>, &str, &str) {
    (out.status.code(), out.stdout.as_str(), out.stderr.as_str())
}

/// No daemon: the command says so, fails, and starts none. A daemon that
/// starts dials at once, so there would be nothing left to ask it.
#[test]
fn mesh_reconnect_without_a_daemon_says_so_and_starts_none() {
    let not_running = "pi-famulus: pi-famulus daemon is not running; start it with 'pi-famulus serve'\n";
    let home = bridge_home("rc-none", json!({}));
    let out = mesh_reconnect(&home, &runtime_dir(&home));
    assert_eq!(outcome(&out), (Some(1), "", not_running));
    // The socket a manager left behind, with nobody listening, is the same case.
    dead_socket(&home.sock());
    let out = mesh_reconnect(&home, &runtime_dir(&home));
    assert_eq!(outcome(&out), (Some(1), "", not_running));
    assert!(home.pidfile_pid().is_none() && !home.reachable(), "the command started a daemon");
}

/// A manager that is there and refuses the connection is running: the
/// command passes on what it answered, and does not advise starting one.
#[test]
fn mesh_reconnect_passes_on_why_a_running_manager_refused_the_connection() {
    let home = bridge_home("rc-refused", json!({}));
    let listener = bind_private_unix(&home.sock());
    // What a manager answers to a hello while it shuts down.
    let manager = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut conn = Conn::new(stream);
        let Recv::Frame(hello) = conn.recv(std::time::Instant::now() + Duration::from_secs(15)) else {
            panic!("the command sent no hello");
        };
        conn.send(&json!({
            "v": 1, "id": hello["id"], "ok": false,
            "error": {"code": "E_INTERNAL", "message": "manager is shutting down"},
        }));
    });
    let out = mesh_reconnect(&home, &runtime_dir(&home));
    assert_eq!(
        outcome(&out),
        (Some(1), "", "pi-famulus: cannot reconnect: E_INTERNAL: manager is shutting down\n")
    );
    manager.join().unwrap();
}

/// A manager socket this user may not open is not "nothing listens" either:
/// the command says what the connect failed with.
#[test]
fn mesh_reconnect_says_when_the_manager_socket_cannot_be_opened() {
    if unsafe { libc::geteuid() } == 0 {
        return; // root ignores file modes; the connect would succeed
    }
    let home = bridge_home("rc-denied", json!({}));
    let _listener = bind_private_unix(&home.sock());
    fs::set_permissions(home.sock(), fs::Permissions::from_mode(0o000)).unwrap();
    let out = mesh_reconnect(&home, &runtime_dir(&home));
    let said = format!("pi-famulus: cannot reconnect: connect {}: ", home.sock().display());
    assert_eq!((out.status.code(), out.stdout.as_str()), (Some(1), ""), "{}", out.stderr);
    assert!(out.stderr.starts_with(&said) && out.stderr.lines().count() == 1, "{}", out.stderr);
}

/// A daemon with nothing to reconnect refuses. The command passes its reason
/// on in words and fails, as `mesh leave` does outside a mesh.
#[test]
fn mesh_reconnect_says_why_there_is_nothing_to_reconnect() {
    let cases = [
        ("rc-nomesh", json!({}), &[][..], "mesh is inactive; there is nothing to reconnect"),
        (
            "rc-local",
            json!({"localOnly": true}),
            &[][..],
            "messaging is local-only; there is no mesh to reconnect",
        ),
        ("rc-off", json!({}), &[("PI_FAMULUS_NO_INTERCOM", "1")][..], "disabled by PI_FAMULUS_NO_INTERCOM"),
    ];
    for (name, messaging, env, reason) in cases {
        let home = bridge_home(name, messaging);
        let _daemon = start_daemon(&home, env);
        // The manager answers a hello once its bridge has started or declined to.
        let _ready = status_conn(&home);
        let out = mesh_reconnect(&home, &runtime_dir(&home));
        let said = format!("pi-famulus: cannot reconnect: {reason}\n");
        assert_eq!(outcome(&out), (Some(1), "", said.as_str()), "{name}");
    }
}

/// A relay section the daemon cannot read (here a pin that is no
/// fingerprint) and no mesh: the daemon takes the request, but it runs no
/// relay link for such a section. The command fails and passes on what is
/// wrong with the relay.
#[test]
fn mesh_reconnect_with_only_a_misconfigured_relay_says_what_is_wrong_with_it() {
    let home = bridge_home(
        "rc-badpin",
        json!({"relay": {"url": "wss://127.0.0.1:1/relay/v1", "key": "bad-pin"}}),
    );
    let _daemon = start_daemon(&home, &[]);
    let _ready = status_conn(&home);
    let out = mesh_reconnect(&home, &runtime_dir(&home));
    assert_eq!(
        outcome(&out),
        (
            Some(1),
            "",
            "pi-famulus: nothing to reconnect: no mesh peer to dial and the relay is not configured correctly \
             (InvalidRelayConfig: use wss://host[:port]/relay/v1 and a SHA-256 SPKI pin)\n"
        )
    );
}

/// In a home whose bridge another home runs, the command asks its own
/// manager, which says who has the bridge. It does not reach the other
/// home's bridge through the socket the two homes share.
#[test]
fn mesh_reconnect_in_a_home_without_the_bridge_says_another_home_runs_it() {
    let first = empty_home("rch1");
    let second = empty_home("rch2");
    let runtime = runtime_dir(&first);
    let _first_daemon = start_daemon(&first, &[("XDG_RUNTIME_DIR", &runtime)]);
    let mut one = current_session(&first, "one-session");
    assert_eq!(register(&mut one, "one-session", "one")["ok"], true);
    let _second_daemon = start_daemon(&second, &[("XDG_RUNTIME_DIR", &runtime)]);
    let mut two = current_session(&second, "two-session");
    let refused = register(&mut two, "two-session", "two");
    assert!(
        refused["error"]["message"].as_str().is_some_and(|m| m.contains(BRIDGE_ELSEWHERE)),
        "{refused}"
    );

    let out = mesh_reconnect(&second, &runtime);
    let said = format!(
        "pi-famulus: cannot reconnect: {BRIDGE_ELSEWHERE}; this home gets it when that one stops\n"
    );
    assert_eq!(outcome(&out), (Some(1), "", said.as_str()));
    // The home that has the bridge is not disturbed.
    assert_eq!(intercom(&mut one, json!({"op":"list"}))["ok"], true);
}

// ---------------------------------------------------------------------------
// `mesh reconnect` counts the devices that `mesh status` lists
// ---------------------------------------------------------------------------

/// One row of a daemon's network status: the address `address` of the device
/// `fingerprint`, which the peer book calls `name` and has at `recorded`. A
/// row in `backoff` says when the address is tried again.
fn peer_row(name: &str, fingerprint: &str, address: &str, state: &str, recorded: &[&str]) -> Value {
    let recorded: Vec<Value> = recorded
        .iter()
        .map(|addr| json!({"addr": addr, "source": "handshake", "last_seen_ms": 1}))
        .collect();
    let mut row = json!({
        "name": name, "fingerprint": fingerprint, "address": address, "all_addrs": recorded,
        "source": "config", "state": state, "pinned": !fingerprint.is_empty(), "configured": true,
    });
    if state == "backoff" {
        row["retry_at_ms"] = json!(30_000);
    }
    row
}

/// What `mesh status` says of its peers and what `mesh reconnect` prints for
/// a daemon that lists `peers`. The daemon is a manager socket that answers
/// the two commands and nothing else: these rows are states that real links
/// pass through only by chance.
fn listed_and_asked(name: &str, peers: Value) -> (String, String) {
    let home = bridge_home(name, json!({}));
    let listener = bind_private_unix(&home.sock());
    let manager = std::thread::spawn(move || {
        for _command in 0..2 {
            let (stream, _) = listener.accept().unwrap();
            let mut conn = Conn::new(stream);
            loop {
                let request = match conn.recv(std::time::Instant::now() + FRAME_WAIT) {
                    Recv::Frame(request) => request,
                    Recv::Closed => break,
                    Recv::Timeout => panic!("a command neither asked nor hung up"),
                };
                let mut answer = match request["type"].as_str() {
                    Some("hello") => json!({"version": "fixture", "pid": 1, "started_at": 0}),
                    Some("network_status") => json!({
                        "enabled": true, "state": "active", "local_only": false,
                        "name": "here", "machine": "here@fixture", "peers": peers,
                    }),
                    Some("messaging_reconnect") => json!({}),
                    other => panic!("a command sent {other:?}"),
                };
                answer["v"] = json!(1);
                answer["id"] = request["id"].clone();
                answer["ok"] = json!(true);
                conn.send(&answer);
            }
        }
    });
    let (dir, runtime) = (home.path.to_string_lossy().into_owned(), runtime_dir(&home));
    let status = run_cli_env(
        &home.path,
        &["mesh", "status"],
        Duration::from_secs(15),
        &[("HOME", &dir), ("XDG_RUNTIME_DIR", &runtime)],
    );
    assert_eq!(status.status.code(), Some(0), "{}", status.stderr);
    let listed = status
        .stdout
        .lines()
        .find_map(|line| line.strip_prefix("peers:"))
        .unwrap_or_else(|| panic!("mesh status printed no peers line:\n{}", status.stdout))
        .trim()
        .to_string();
    let asked = mesh_reconnect(&home, &runtime);
    assert_eq!((asked.status.code(), asked.stderr.as_str()), (Some(0), ""), "{}", asked.stdout);
    manager.join().unwrap();
    (listed, asked.stdout)
}

/// `mesh status` lists one entry for each device, and `mesh reconnect`
/// counts the same entries. They used to differ for a device none of whose
/// rows has a fingerprint (its two addresses were "2 mesh peers" of "1
/// device") and for a key typed in capitals (one peer of "2 devices").
#[test]
fn mesh_reconnect_counts_the_devices_that_mesh_status_lists() {
    let key = "ab".repeat(32);
    let capitals = key.to_uppercase();
    let at = ["10.0.0.1:7447", "10.0.0.2:7447"];
    let cases = [
        (
            // Two addresses of cube, both added without a key.
            "rc-nokey",
            json!([peer_row("cube", "", at[0], "backoff", &at), peer_row("cube", "", at[1], "connecting", &at)]),
            "1 device, 0 connected",
            "1 mesh peer (0 connected)",
        ),
        (
            "rc-capitals",
            json!([
                peer_row("cube", &capitals, at[0], "backoff", &at),
                peer_row("cube", &key, at[1], "connected-outbound", &at),
            ]),
            "1 device, 1 connected",
            "1 mesh peer (1 connected)",
        ),
        (
            // A linked device: its other address is not dialled meanwhile.
            "rc-standby",
            json!([peer_row("cube", &key, at[0], "standby", &at), peer_row("cube", &key, at[1], "connected-inbound", &at)]),
            "1 device, 1 connected",
            "1 mesh peer (1 connected)",
        ),
        (
            // Addresses where no device has answered are dialled like the rest.
            "rc-unknown",
            json!([
                peer_row("cube", &key, at[1], "connected-outbound", &at),
                peer_row("", "", "10.0.0.8:7447", "backoff", &[]),
                peer_row("", "", "10.0.0.9:7447", "backoff", &[]),
            ]),
            "1 device, 1 connected, 2 unidentified addresses",
            "3 mesh peers (1 connected)",
        ),
    ];
    for (name, peers, listed, asked) in cases {
        assert_eq!(
            listed_and_asked(name, peers),
            (listed.to_string(), format!("reconnect requested for {asked}\n")),
            "{name}"
        );
    }
}

// ---------------------------------------------------------------------------
// A leftover `enabled: false`
// ---------------------------------------------------------------------------

/// `enabled: false` was written when the key was the switch. It is ignored
/// as `enabled: true` is: a machine that has a mesh identity runs its mesh
/// with the key in the file, the same as without it. `localOnly: true` is
/// the setting that keeps a machine off the mesh and the relay, and it does
/// that with the leftover key beside it too.
#[test]
fn a_leftover_enabled_false_does_not_keep_a_machine_with_a_mesh_identity_off_the_network() {
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let listen = free.local_addr().unwrap().to_string();
    drop(free);
    let mesh = json!({"listen": listen, "lanDiscovery": false});
    let home = bridge_home("onmesh", json!({"enabled": false, "mesh": mesh}));
    let out = run_cli(&home.path, &["mesh", "init", "--name", "on-the-mesh"], Duration::from_secs(15));
    assert!(out.status.success(), "{}{}", out.stdout, out.stderr);
    let _daemon = start_daemon(&home, &[]);
    let mut alice = current_session(&home, "alice-session");
    let mut bob = current_session(&home, "bob-session");
    assert_eq!(register(&mut alice, "alice-session", "alice")["ok"], true);
    assert_eq!(register(&mut bob, "bob-session", "bob")["ok"], true);
    let sent = intercom(
        &mut alice,
        json!({"op":"send","to":"pi/bob-session","body":"ping","reply_to":"pi/alice-session"}),
    );
    assert_eq!(sent["status"], "delivered", "{sent}");
    assert_eq!(frame(&mut bob, "deliver")["body"], "ping");

    assert!(
        poll_true(Duration::from_secs(15), || std::net::TcpStream::connect(&listen).is_ok()),
        "the mesh listener never came up on {listen}"
    );
    let status = status_json(&home);
    assert_eq!(status["messaging"]["state"], "active", "{status}");
    assert_eq!(status["messaging"]["mesh_state"], "active", "{status}");
    assert_eq!(status["network"]["local_only"], false, "{status}");
    assert_eq!(status["network"]["mesh"]["listen"], listen, "{status}");

    let out = doctor(&home);
    assert!(
        out.stdout
            .lines()
            .any(|line| line.starts_with("ok    mesh listener: listening on ") && line.contains(&listen)),
        "{}",
        out.stdout
    );
    let warned: Vec<&str> = out
        .stdout
        .lines()
        .filter(|line| line.starts_with("warn  messaging config: \"enabled\""))
        .collect();
    assert_eq!(warned.len(), 1, "{}", out.stdout);
    assert!(warned[0].contains("is set and ignored"), "{}", warned[0]);
    // The file is the user's: the key stays where it is.
    let config: Value = serde_json::from_str(&fs::read_to_string(home.path.join("config.json")).unwrap()).unwrap();
    assert_eq!(config["messaging"]["enabled"], false, "{config}");

    // The setting the warning names takes the same machine off its mesh.
    fs::write(
        home.path.join("config.json"),
        json!({"messaging": {
            "enabled": false, "localOnly": true, "mesh": mesh,
            "sock": home.path.join("i.sock"), "stateDir": home.path.join("state"),
        }})
        .to_string(),
    )
    .unwrap();
    let out = run_cli(&home.path, &["reload"], Duration::from_secs(15));
    assert!(out.status.success(), "{}{}", out.stdout, out.stderr);
    let status = poll_until(Duration::from_secs(15), || {
        let status = status_json(&home);
        (status["messaging"]["state"] == "localOnly").then_some(status)
    })
    .unwrap_or_else(|| panic!("never local only: {}", status_json(&home)));
    assert_eq!(status["messaging"]["mesh_state"], "localOnly", "{status}");
    assert_eq!(status["network"]["local_only"], true, "{status}");
    assert!(
        std::net::TcpStream::connect(&listen).is_err(),
        "the mesh listener is bound on {listen}"
    );
}

// ---------------------------------------------------------------------------
// Where these tests' daemons put their sockets
// ---------------------------------------------------------------------------

/// The bridge publishes sockets for Claude Code into a directory the whole
/// machine shares. A test daemon keeps them in its own home instead.
#[test]
fn a_test_daemon_keeps_its_claude_sockets_out_of_the_shared_directory() {
    let home = bridge_home("ccdir", json!({"localOnly": true}));
    let daemon = start_daemon(&home, &[]);
    let mut alice = session(&home, "alice-session");
    assert_eq!(register(&mut alice, "alice-session", "alice")["ok"], true);
    let name = format!("{}.sock", daemon.id());
    let own = home.path.join("cc-socks").join(&name);
    assert!(poll_true(Duration::from_secs(10), || own.exists()), "no {}", own.display());
    assert!(!std::path::Path::new("/tmp/cc-socks").join(&name).exists());
}
