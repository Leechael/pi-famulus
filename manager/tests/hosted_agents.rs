//! Hosted subagents: the daemon runs a `pi --mode rpc` stand-in and relays JSONL.
#![cfg(unix)]

mod common;

use common::*;
use serde_json::{json, Value};
use std::fs;
use std::time::Duration;

const FAKE_PI: &str = r#"
import json, sys, os, time
def hold(var):
    gate = os.environ.get(var, "")
    if gate and os.path.exists(gate):
        open(gate + ".held", "w").close()
        for _ in range(2000):
            if not os.path.exists(gate):
                break
            time.sleep(0.01)
def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
if os.environ.get("ARGV_LOG"):
    with open(os.environ["ARGV_LOG"], "a") as log:
        log.write(json.dumps(sys.argv[1:]) + "\n")
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    rid = msg.get("id")
    kind = msg.get("type")
    def reply(data):
        emit({"type": "response", "id": rid, "command": kind, "success": True, "data": data})
    if kind == "get_state":
        hold("HOLD_STATE")
        if os.environ.get("FAIL_STATE"):
            sys.exit(1)
        reply({
            "sessionId": os.environ.get("PI_FAMULUS_CHILD_ID", "x"),
            "sessionFile": os.environ.get("FAKE_SESSION_FILE", "/tmp/fake-session.jsonl"),
            "isStreaming": False,
            "messageCount": 0,
        })
    elif kind == "prompt" and msg.get("message") == "tool-only-abort":
        reply({"disposition": "started"})
        emit({"type": "agent_start"})
        emit({"type": "message_end", "message": {"role": "assistant", "content": [{"type": "toolCall", "id": "t1", "name": "bash", "arguments": {}}]}})
        emit({"type": "agent_end"})
        emit({"type": "agent_settled", "aborted": True})
    elif kind == "prompt" and msg.get("message") == "no-reply-abort":
        reply({"disposition": "started"})
        emit({"type": "agent_start"})
        emit({"type": "agent_settled", "aborted": True})
    elif kind == "prompt":
        reply({"disposition": "started"})
        emit({"type": "agent_start"})
        emit({"type": "message_end", "message": {"role": "assistant", "content": [{"type": "text", "text": "pong"}]}})
        emit({"type": "agent_end"})
        emit({"type": "agent_settled"})
    elif kind == "abort":
        reply({})
        emit({"type": "agent_settled", "aborted": True})
    else:
        reply({})
# stdin closed: the daemon parked this child, and it may still be working.
if os.path.exists(os.environ.get("LATE_TURN", "")):
    emit({"type": "agent_start"})
    hold("LATE_TURN")
"#;

fn spawn_fake(home: &Home, conn: &mut Conn, child_id: &str) -> Value {
    let script = home.path.join("fake-pi.py");
    if !script.exists() {
        fs::write(&script, FAKE_PI).unwrap();
    }
    let session = home.path.join(format!("{child_id}.jsonl"));
    let mut env = task_env();
    env["FAKE_SESSION_FILE"] = json!(session);
    conn.request_ok(json!({
        "type": "agent_spawn",
        "child_id": child_id,
        "run_id": "run_hosted",
        "name": "worker",
        "argv": ["python3", script],
        "cwd": "/tmp",
        "env": env,
    }))
}

#[test]
fn hosted_prompt_is_relayed_and_lookup_sees_the_session() {
    let home = Home::new("hosted-relay");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-host");
    let spawned = spawn_fake(&home, &mut conn, "ch_aabbccdd");
    assert_eq!(spawned["residency"], "warm", "{spawned}");
    // get_state said the child is not streaming, so it is idle rather than stuck in starting.
    assert_eq!(spawned["activity"], "idle", "{spawned}");
    let prompted = conn.request_ok(json!({
        "type": "agent_input",
        "child_id": "ch_aabbccdd",
        "op": "prompt",
        "text": "hi",
        "source": "parent",
    }));
    assert_eq!(prompted["disposition"], "started", "{prompted}");
    let found = conn.request_ok(json!({
        "type": "hosted_lookup",
        "session_id": "ch_aabbccdd",
    }));
    assert_eq!(found["hosted"]["child_id"], "ch_aabbccdd", "{found}");
    assert_eq!(found["hosted"]["residency"], "warm");
}

#[test]
fn a_warm_agent_keeps_the_daemon_alive_after_its_parent_disconnects() {
    let home = Home::new("hosted-lifetime");
    let daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-life");
    let spawned = spawn_fake(&home, &mut conn, "ch_lifeline");
    assert_eq!(spawned["ok"], json!(true));
    drop(conn);
    // Past the 5s idle grace on the daemon's own clock: a real sleep never
    // moves the manual clock, so under test-clock it proved nothing.
    home.settle();
    home.advance_now(6_000);
    home.settle();
    let mut again = home.connect();
    let hello = again.hello_cli();
    assert_eq!(
        hello["ok"],
        json!(true),
        "daemon exited while a subagent was warm: {hello}"
    );
    drop(again);
    drop(daemon);
}

#[test]
fn warm_child_visibility_tracks_daemon_death_and_restart() {
    let home = Home::new("hosted-visibility");
    let mut daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-gone");
    spawn_fake(&home, &mut conn, "ch_visibility");
    let records = home.path.join("sessions/sess-gone/agents");
    fs::create_dir_all(&records).unwrap();
    fs::write(records.join("ch_visibility.json"), json!({
        "v":1,"kind":"agent","child_id":"ch_visibility","run_id":"run_hosted",
        "session_id":"sess-gone","name":"worker","agent":"worker","status":"running",
        "started_at": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64
    }).to_string()).unwrap();
    drop(conn);
    let shown = || {
        let out = home.cli(
            &["show", "ch_visibility", "--json"],
            Duration::from_secs(10),
        );
        assert!(out.status.success(), "{}", out.stderr);
        serde_json::from_str::<Value>(&out.stdout).unwrap()
    };
    assert_eq!(
        shown()["agent"]["status"],
        "running",
        "warm child outlives parent"
    );
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    assert_eq!(
        shown()["agent"]["status"],
        "interrupted",
        "dead daemon cannot own warm children"
    );
    let _restarted = home.start_daemon();
    let mut cli = home.connect();
    cli.hello_cli();
    let lookup = cli.request_ok(json!({"type":"hosted_lookup","session_id":"ch_visibility"}));
    assert_eq!(lookup["hosted"]["residency"], "parked");
    let disk: Value =
        serde_json::from_slice(&fs::read(home.path.join("agents/ch_visibility.json")).unwrap())
            .unwrap();
    assert_eq!(
        disk["residency"], "parked",
        "persist the restart reset for offline readers"
    );
    assert_eq!(disk["activity"], "idle");
    assert_eq!(
        shown()["agent"]["status"],
        "interrupted",
        "restart must not resurrect the old process"
    );
    let listed = home.cli(&["ls", "--all", "--json"], Duration::from_secs(10));
    assert!(listed.status.success(), "{}", listed.stderr);
    let rows: Vec<Value> = serde_json::from_str(&listed.stdout).unwrap();
    assert!(!rows
        .iter()
        .any(|row| row["id"] == "ch_visibility" && row["running"] == true));
}

/// A hosted child's foreground shell must not keep running after the
/// child process is gone.
#[test]
fn a_killed_hosted_child_stops_its_shell() {
    let home = Home::new("hosted-orphan-shell");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-orphan");
    let spawned = spawn_fake(&home, &mut conn, "ch_orphan01");
    let child_pid = spawned["pid"].as_u64().unwrap_or(0) as u32;
    assert!(child_pid > 0, "hosted child pid from spawn: {spawned}");
    let (task_id, _shell_pid) = conn.start_with(json!({
        "type": "start",
        "kind": "shell",
        "command": "sleep 300",
        "cwd": task_cwd(),
        "env": task_env(),
        "run_in_background": true,
        "origin": {"via": "child-bash", "child_id": "ch_orphan01", "run_id": "run_hosted"},
    }));
    assert_eq!(conn.task(&task_id).unwrap()["status"], "running");
    let _ = unsafe { libc::kill(child_pid as i32, libc::SIGKILL) };
    let stopped = poll_until(Duration::from_secs(5), || {
        let rec = conn.task(&task_id)?;
        (rec["status"] != "running").then_some(rec)
    });
    let rec = stopped.expect("the child's shell must stop after the hosted process dies");
    assert_ne!(rec["status"], "running", "{rec}");
}

const BUSY_PI: &str = r#"
import json, sys, os, threading
def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
abort_file = os.environ.get("ABORT_FILE", "")
started_file = os.environ.get("STARTED_FILE", "")
stop = threading.Event()
def work():
    if started_file:
        open(started_file, "w").write("started")
    stop.wait(120)
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    rid = msg.get("id")
    kind = msg.get("type")
    def reply(data):
        emit({"type": "response", "id": rid, "command": kind, "success": True, "data": data})
    if kind == "get_state":
        reply({
            "sessionId": os.environ.get("PI_FAMULUS_CHILD_ID", "x"),
            "sessionFile": os.environ.get("FAKE_SESSION_FILE", "/tmp/fake-session.jsonl"),
            "isStreaming": not stop.is_set() and os.path.exists(started_file) if started_file else False,
            "messageCount": 0,
        })
    elif kind == "prompt":
        reply({"disposition": "started"})
        emit({"type": "agent_start"})
        threading.Thread(target=work, daemon=True).start()
    elif kind == "abort":
        if abort_file:
            open(abort_file, "w").write("aborted")
        stop.set()
        reply({})
        emit({"type": "agent_settled", "aborted": True})
    else:
        reply({})
"#;

fn spawn_busy(
    home: &Home,
    conn: &mut Conn,
    child_id: &str,
) -> (Value, std::path::PathBuf, std::path::PathBuf) {
    let script = home.path.join("busy-pi.py");
    if !script.exists() {
        fs::write(&script, BUSY_PI).unwrap();
    }
    let session = home.path.join(format!("{child_id}.jsonl"));
    let abort_file = home.path.join(format!("{child_id}.aborted"));
    let started_file = home.path.join(format!("{child_id}.started"));
    let mut env = task_env();
    env["FAKE_SESSION_FILE"] = json!(session);
    env["ABORT_FILE"] = json!(abort_file);
    env["STARTED_FILE"] = json!(started_file);
    let spawned = conn.request_ok(json!({
        "type": "agent_spawn",
        "child_id": child_id,
        "run_id": "run_hosted",
        "name": "worker",
        "argv": ["python3", script],
        "cwd": "/tmp",
        "env": env,
    }));
    conn.request_ok(json!({
        "type": "agent_input",
        "child_id": child_id,
        "op": "prompt",
        "text": "work",
        "source": "parent",
    }));
    let running = poll_until(Duration::from_secs(5), || {
        let found = conn.request(json!({"type": "hosted_lookup", "session_id": child_id}));
        (found["hosted"]["activity"] == "running").then_some(())
    });
    assert!(running.is_some(), "busy child never started: {spawned}");
    (spawned, abort_file, started_file)
}

#[test]
fn a_parent_reconnect_within_grace_does_not_abort_a_running_child() {
    let home = Home::new("hosted-grace-rebind");
    fs::write(
        home.path.join("config.json"),
        r#"{"hosted":{"parentDisconnectGraceMs":15000}}"#,
    )
    .unwrap();
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-grace");
    let (_spawned, abort_file, _) = spawn_busy(&home, &mut conn, "ch_grace01");
    drop(conn);
    let disconnected = poll_until(Duration::from_secs(5), || {
        let text = fs::read_to_string(home.path.join("sessions/sess-grace/events.jsonl")).ok()?;
        text.contains("session.disconnect").then_some(())
    });
    assert!(
        disconnected.is_some(),
        "parent disconnect was never recorded"
    );
    let mut again = home.connect();
    again.hello_ext("sess-grace");
    home.wait_timer("agent-retention", 250);
    home.advance_now(20_000);
    home.settle();
    assert!(
        !abort_file.exists(),
        "running child was aborted after a same-session reconnect"
    );
    let found = again.request_ok(json!({"type": "hosted_lookup", "session_id": "ch_grace01"}));
    assert_eq!(found["hosted"]["activity"], "running", "{found}");
}

#[test]
fn a_parent_that_does_not_reconnect_aborts_after_grace() {
    let home = Home::new("hosted-grace-expire");
    fs::write(
        home.path.join("config.json"),
        r#"{"hosted":{"parentDisconnectGraceMs":15000}}"#,
    )
    .unwrap();
    let _daemon = home.start_daemon();
    let mut supervisor = home.connect();
    supervisor.hello_cli();
    supervisor.request_ok(json!({"type": "supervise"}));
    let mut conn = home.connect();
    conn.hello_ext("sess-expire");
    let (_spawned, abort_file, _) = spawn_busy(&home, &mut conn, "ch_grace02");
    drop(conn);
    let disconnected = poll_until(Duration::from_secs(5), || {
        let text = fs::read_to_string(home.path.join("sessions/sess-expire/events.jsonl")).ok()?;
        text.contains("session.disconnect").then_some(())
    });
    assert!(
        disconnected.is_some(),
        "parent disconnect was never recorded"
    );
    home.wait_timer("agent-retention", 250);
    home.advance_now(15_000);
    home.settle();
    let aborted = poll_until(Duration::from_secs(5), || abort_file.exists().then_some(()));
    assert!(
        aborted.is_some(),
        "running child was not aborted after the disconnect grace elapsed"
    );
    drop(supervisor);
}

/// An interactive pi that opens a parked child's session holds it only while
/// it is connected.
#[test]
fn a_claimed_child_is_spawnable_again_once_the_claimer_is_gone() {
    let home = Home::new("hosted-claim");
    let _daemon = home.start_daemon();
    let mut parent = home.connect();
    parent.hello_ext("sess-parent");
    let spawned = spawn_fake(&home, &mut parent, "ch_c1a1ed00");
    let session = spawned["session_file"].as_str().unwrap().to_string();
    fs::write(&session, "{}\n").unwrap();
    parent.request_ok(json!({"type": "agent_park", "child_id": "ch_c1a1ed00"}));

    let mut claimer = home.connect();
    claimer.request_ok(json!({
        "type": "hello", "client_kind": "extension", "session_id": "sess-claimer",
        "pi_pid": std::process::id(), "session_file": session,
        "protocol": pi_famulus::proto::PROTOCOL, "extension_version": "test",
    }));
    let respawn = |conn: &mut Conn| {
        let script = home.path.join("fake-pi.py");
        let mut env = task_env();
        env["FAKE_SESSION_FILE"] = json!(session);
        conn.request(json!({
            "type": "agent_spawn", "child_id": "ch_c1a1ed00", "run_id": "run_hosted",
            "name": "worker", "argv": ["python3", script], "cwd": "/tmp", "env": env,
        }))
    };
    let refused = respawn(&mut parent);
    assert_eq!(refused["ok"], json!(false), "{refused}");

    drop(claimer);
    // The child goes back to the parent it was taken from, which may address
    // it again without spawning first.
    let record = home.path.join("agents/ch_c1a1ed00.json");
    let returned = poll_until(Duration::from_secs(5), || {
        let v: Value = serde_json::from_slice(&fs::read(&record).ok()?).ok()?;
        (v["parent_session"] == "sess-parent").then_some(())
    });
    assert!(returned.is_some(), "still the claimer's child");
    parent.request_ok(json!({"type": "agent_park", "child_id": "ch_c1a1ed00"}));
    let again = poll_until(Duration::from_secs(5), || {
        let reply = respawn(&mut parent);
        (reply["ok"] == json!(true)).then_some(reply)
    });
    assert!(
        again.is_some(),
        "still refused after the claimer disconnected"
    );
}

/// Parking or taking over a claimed child ends its process, not the claim.
#[test]
fn parking_a_claimed_child_leaves_it_the_claimers() {
    let home = Home::new("hosted-claim-park");
    let _daemon = home.start_daemon();
    let mut parent = home.connect();
    parent.hello_ext("sess-parent");
    let spawned = spawn_fake(&home, &mut parent, "ch_c1a1ed02");
    let session = std::path::PathBuf::from(spawned["session_file"].as_str().unwrap());
    fs::write(&session, "{}\n").unwrap();
    parent.request_ok(json!({"type": "agent_park", "child_id": "ch_c1a1ed02"}));
    let mut claimer = open_as_parent(&home, "sess-claimer", &session);
    let mut cli = home.connect();
    cli.hello_cli();

    for request in ["agent_park", "agent_takeover"] {
        claimer.request_ok(json!({"type": request, "child_id": "ch_c1a1ed02"}));

        let held = ("sess-claimer".to_string(), "external".to_string());
        assert_eq!(reported(&mut cli, "ch_c1a1ed02"), held, "{request}");
        assert_eq!(recorded_holder(&home, "ch_c1a1ed02"), held, "{request}");
    }

    drop(claimer);
    let returned = ("sess-parent".to_string(), "parent".to_string());
    let back = poll_until(Duration::from_secs(5), || {
        (reported(&mut cli, "ch_c1a1ed02") == returned).then_some(())
    });
    assert!(back.is_some(), "{:?}", reported(&mut cli, "ch_c1a1ed02"));
    assert_eq!(recorded_holder(&home, "ch_c1a1ed02"), returned);
}

/// The child's parent is always a claimer that is still there, while one is.
#[test]
fn a_claimed_child_follows_whichever_claimer_is_left() {
    let home = Home::new("hosted-two-claimers");
    let _daemon = home.start_daemon();
    let mut parent = home.connect();
    parent.hello_ext("sess-parent");
    let mut cli = home.connect();
    cli.hello_cli();
    let held = |session: &str, driver: &str| (session.to_string(), driver.to_string());

    // A claims, then B. Either may be the first to leave.
    for (child_id, [a, b], b_leaves_first) in [
        ("ch_c1a1ed03", ["sess-a1", "sess-b1"], true),
        ("ch_c1a1ed04", ["sess-a2", "sess-b2"], false),
    ] {
        let (first_to_leave, left) = if b_leaves_first { (b, a) } else { (a, b) };
        let spawned = spawn_fake(&home, &mut parent, child_id);
        let session = std::path::PathBuf::from(spawned["session_file"].as_str().unwrap());
        fs::write(&session, "{}\n").unwrap();
        parent.request_ok(json!({"type": "agent_park", "child_id": child_id}));
        let mut claimers = [a, b].map(|id| Some((id, open_as_parent(&home, id, &session))));
        assert_eq!(reported(&mut cli, child_id), held(b, "external"));

        for claimer in &mut claimers {
            claimer.take_if(|(id, _)| *id == first_to_leave);
        }
        wait_disconnected(&home, first_to_leave);

        assert_eq!(reported(&mut cli, child_id), held(left, "external"));
        assert_eq!(recorded_holder(&home, child_id), held(left, "external"));
        let (_, mut last) = claimers.into_iter().flatten().next().unwrap();
        last.request_ok(json!({"type": "agent_park", "child_id": child_id}));

        drop(last);
        wait_disconnected(&home, left);
        assert_eq!(reported(&mut cli, child_id), held("sess-parent", "parent"));
        assert_eq!(
            recorded_holder(&home, child_id),
            held("sess-parent", "parent")
        );
    }
}

/// Wait until the daemon has let go of `session`'s connection: it records the
/// disconnect in the same hold of its lock.
fn wait_disconnected(home: &Home, session: &str) {
    let events = home.path.join(format!("sessions/{session}/events.jsonl"));
    let gone = poll_until(Duration::from_secs(5), || {
        fs::read_to_string(&events)
            .ok()?
            .contains("session.disconnect")
            .then_some(())
    });
    assert!(gone.is_some(), "{session} was never disconnected");
}

/// The parent session and driver the daemon reports for `child_id`.
fn reported(conn: &mut Conn, child_id: &str) -> (String, String) {
    let reply = conn.request_ok(json!({"type": "hosted_lookup", "session_id": child_id}));
    holder(&reply["hosted"])
}

/// The same two, as the control record on disk has them.
fn recorded_holder(home: &Home, child_id: &str) -> (String, String) {
    let record = fs::read(home.path.join(format!("agents/{child_id}.json"))).unwrap();
    holder(&serde_json::from_slice(&record).unwrap())
}

fn holder(state: &Value) -> (String, String) {
    let field = |key: &str| state[key].as_str().unwrap_or_default().to_string();
    (field("parent_session"), field("driver"))
}

/// The archive sweep must not take the file out from under a connected pi.
#[test]
fn a_session_file_a_connected_pi_reported_outlives_the_archive_retention() {
    let home = Home::new("hosted-open-file");
    fs::write(
        home.path.join("config.json"),
        r#"{"subagentSessionRetention":"2s"}"#,
    )
    .unwrap();
    let _daemon = home.start_daemon();
    let mut cli = home.connect();
    cli.hello_cli();
    // The startup sweeps are over once the first tick is armed.
    home.wait_timer("gc", 10_000);
    let archive = home.path.join("agents/sessions");
    fs::create_dir_all(&archive).unwrap();
    let file = archive.join("2026_ch_0be70000.jsonl");
    fs::write(&file, "{}\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(3_600))
        .unwrap();
    let mut pi = home.connect();
    pi.request_ok(json!({
        "type": "hello", "client_kind": "extension", "session_id": "sess-open",
        "pi_pid": std::process::id(), "session_file": file,
        "protocol": pi_famulus::proto::PROTOCOL, "extension_version": "test",
    }));
    // One whole GC tick: the next is armed only after the sweeps. The first
    // comes early, the rest an interval apart.
    let tick = |ms: u64| {
        home.advance("gc", ms);
        home.wait_timer("gc", 60_000);
    };
    tick(10_000);
    let status = cli.request_ok(json!({"type": "status"}));
    assert_eq!(status["sessions"][0]["connected"], json!(true), "{status}");
    assert!(file.exists(), "unlinked while its pi is connected");

    drop(pi);
    let events = home.path.join("sessions/sess-open/events.jsonl");
    let gone = poll_until(Duration::from_secs(5), || {
        fs::read_to_string(&events)
            .ok()?
            .contains("session.disconnect")
            .then_some(())
    });
    assert!(gone.is_some(), "disconnect was never recorded");
    tick(60_000);
    assert!(file.exists(), "a user's pi opened it: it is claimed");
}

/// `agent_spawn` of the fake pi with `flags` after the script. The second
/// value is the file it appends its argv to each time it starts.
fn spawn_with(
    home: &Home,
    conn: &mut Conn,
    child_id: &str,
    run_id: &str,
    flags: &[&str],
) -> (Value, std::path::PathBuf) {
    let script = home.path.join("fake-pi.py");
    fs::write(&script, FAKE_PI).unwrap();
    let log = home.path.join(format!("{child_id}.argv"));
    let mut env = task_env();
    env["ARGV_LOG"] = json!(log);
    env["FAKE_SESSION_FILE"] = json!(home.path.join(format!("{child_id}.jsonl")));
    let mut argv = vec!["python3".to_string(), script.display().to_string()];
    argv.extend(flags.iter().map(|f| f.to_string()));
    let reply = conn.request(json!({
        "type": "agent_spawn", "child_id": child_id, "run_id": run_id,
        "name": "worker", "argv": argv, "cwd": "/tmp", "env": env,
    }));
    (reply, log)
}

fn started_with(log: &std::path::Path) -> Vec<Vec<String>> {
    fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn a_spawn_naming_a_session_file_that_is_nowhere_starts_nothing() {
    let home = Home::new("hosted-no-session");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-no-file");
    let archive = home.path.join("agents/sessions");
    fs::create_dir_all(&archive).unwrap();
    // The same child id, another file: never a substitute.
    fs::write(archive.join("2026-02-02_ch_00000a11.jsonl"), "{}\n").unwrap();
    let missing = home.path.join("old/2026-01-01_ch_00000a11.jsonl");
    let missing = missing.to_str().unwrap();

    let (reply, log) = spawn_with(
        &home,
        &mut conn,
        "ch_00000a11",
        "r",
        &["--session", missing],
    );
    assert_eq!(reply["ok"], json!(false), "{reply}");
    assert!(
        reply["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains(missing)),
        "{reply}"
    );
    assert!(started_with(&log).is_empty());
}

#[test]
fn a_launch_is_started_as_sent_whatever_the_archive_holds() {
    let home = Home::new("hosted-launch");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-launch");
    let archive = home.path.join("agents/sessions");
    fs::create_dir_all(&archive).unwrap();
    // Another run's conversation under the same 32-bit id.
    fs::write(archive.join("2026-02-02_ch_00000b22.jsonl"), "{}\n").unwrap();
    // The extension writes its record before the daemon hears of the child.
    let records = home.path.join("sessions/sess-launch/agents");
    fs::create_dir_all(&records).unwrap();
    fs::write(
        records.join("ch_00000b22.json"),
        json!({"child_id": "ch_00000b22", "status": "pending"}).to_string(),
    )
    .unwrap();
    let dir = archive.to_str().unwrap();
    for (child, flags) in [
        ("ch_00000b22", vec!["--session-id", "ch_00000b22"]),
        (
            "ch_00000b33",
            vec!["--session-dir", dir, "--session-id", "ch_00000b22"],
        ),
    ] {
        let (reply, log) = spawn_with(&home, &mut conn, child, "r", &flags);
        assert_eq!(reply["ok"], json!(true), "{reply}");
        assert_eq!(started_with(&log), [flags]);
    }
}

#[test]
fn a_spawn_for_another_run_of_a_known_child_is_refused_and_changes_nothing() {
    let home = Home::new("hosted-run");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-run");
    let (reply, log) = spawn_with(&home, &mut conn, "ch_00000c33", "run_one", &[]);
    assert_eq!(reply["ok"], json!(true), "{reply}");
    let session = home.path.join("ch_00000c33.jsonl");
    fs::write(&session, "{}\n").unwrap();
    conn.request_ok(json!({
        "type": "agent_input", "child_id": "ch_00000c33", "op": "prompt",
        "text": "hi", "source": "parent",
    }));
    replied(&home, "ch_00000c33");
    conn.request_ok(json!({"type": "agent_park", "child_id": "ch_00000c33"}));
    // The parked child's process exits on its own time and stamps `idle_since`
    // again when it does, so that field is not part of what a refusal may change.
    let record = || -> Value {
        let mut rec: Value =
            serde_json::from_slice(&fs::read(home.path.join("agents/ch_00000c33.json")).unwrap())
                .unwrap();
        rec.as_object_mut().unwrap().remove("idle_since");
        rec
    };
    let before = record();

    let mut other = home.connect();
    other.hello_ext("sess-other");
    let (reply, _) = spawn_with(&home, &mut other, "ch_00000c33", "run_two", &[]);
    assert_eq!(reply["ok"], json!(false), "{reply}");
    assert_eq!(record(), before);
    assert_eq!(started_with(&log).len(), 1);

    // The same run resumes the record's file, by path, whatever it asks for.
    let flags = ["--session-dir", "/elsewhere", "--session-id", "ch_00000c33"];
    let (reply, _) = spawn_with(&home, &mut conn, "ch_00000c33", "run_one", &flags);
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(
        started_with(&log)[1],
        ["--session", session.to_str().unwrap()]
    );

    // With the file gone it does not start blank.
    conn.request_ok(json!({"type": "agent_park", "child_id": "ch_00000c33"}));
    fs::remove_file(&session).unwrap();
    let (reply, _) = spawn_with(&home, &mut conn, "ch_00000c33", "run_one", &flags);
    assert_eq!(reply["ok"], json!(false), "{reply}");
    assert_eq!(started_with(&log).len(), 2);
}

/// Wait until the child's first turn has settled, as recorded.
fn replied(home: &Home, child_id: &str) {
    let record = home.path.join(format!("agents/{child_id}.json"));
    let settled = poll_until(Duration::from_secs(5), || {
        let v: Value = serde_json::from_slice(&fs::read(&record).ok()?).ok()?;
        v["last_settle"].is_string().then_some(())
    });
    assert!(settled.is_some(), "the turn never settled");
}

/// pi writes its session file at the first reply. A child stopped before
/// that has a recorded file which never existed, and nothing to lose.
#[test]
fn a_child_that_never_replied_is_launched_again() {
    let home = Home::new("hosted-never");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-never");
    let flags = ["--session-id", "ch_00000d44"];
    let (reply, log) = spawn_with(&home, &mut conn, "ch_00000d44", "r", &flags);
    assert_eq!(reply["ok"], json!(true), "{reply}");
    conn.request_ok(json!({"type": "agent_park", "child_id": "ch_00000d44"}));

    let (reply, _) = spawn_with(&home, &mut conn, "ch_00000d44", "r", &flags);

    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(started_with(&log), [flags, flags]);
    let lines = fs::read_to_string(home.path.join("manager.log")).unwrap();
    assert!(lines.contains("ch_00000d44 never replied"), "{lines}");
}

#[test]
fn a_child_that_replied_is_not_started_empty_after_a_restart() {
    let home = Home::new("hosted-replied");
    let mut daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-replied");
    let flags = ["--session-id", "ch_00000e55"];
    let (reply, log) = spawn_with(&home, &mut conn, "ch_00000e55", "r", &flags);
    assert_eq!(reply["ok"], json!(true), "{reply}");
    conn.request_ok(json!({
        "type": "agent_input", "child_id": "ch_00000e55", "op": "prompt",
        "text": "hi", "source": "parent",
    }));
    replied(&home, "ch_00000e55");
    conn.request_ok(json!({"type": "agent_park", "child_id": "ch_00000e55"}));
    drop(conn);
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    let _restarted = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-replied");

    let (reply, _) = spawn_with(&home, &mut conn, "ch_00000e55", "r", &flags);

    assert_eq!(reply["ok"], json!(false), "{reply}");
    assert_eq!(started_with(&log).len(), 1);
}

/// A record the daemon did not load, as `id`'s under `run_id` r, with
/// `fields` set. Returns the session file it names.
fn unloaded_record(home: &Home, id: &str, fields: Value) -> std::path::PathBuf {
    let session = home.path.join(format!("{id}.jsonl"));
    fs::write(&session, "{}\n").unwrap();
    let mut record = json!({
        "child_id": id, "parent_session": "sess-unloaded", "run_id": "r",
        "name": "worker", "token": "t", "argv": ["pi"], "cwd": "/tmp",
        "residency": "parked", "activity": "idle", "driver": "parent",
        "session_file": session, "pi_session_id": null,
        "cache_expires_at": null, "last_text": "",
    });
    for (key, value) in fields.as_object().unwrap() {
        record[key] = value.clone();
    }
    fs::create_dir_all(home.path.join("agents")).unwrap();
    fs::write(
        home.path.join(format!("agents/{id}.json")),
        record.to_string(),
    )
    .unwrap();
    session
}

fn record_of(home: &Home, id: &str) -> Value {
    let record = fs::read(home.path.join(format!("agents/{id}.json"))).unwrap();
    serde_json::from_slice(&record).unwrap()
}

/// Spawning a child the daemon had not loaded keeps what its record says, so
/// the daemon that comes next resumes it too.
#[test]
fn a_child_spawned_from_its_record_keeps_what_the_record_says() {
    for (id, field) in [("ch_00000a02", "claimed"), ("ch_00000a01", "had_turn")] {
        let home = Home::new("hosted-unloaded");
        let mut daemon = home.start_daemon();
        let session = unloaded_record(&home, id, json!({"had_turn": true, field: true}));
        let mut conn = home.connect();
        conn.hello_ext("sess-unloaded");
        let flags = ["--session-id", id];
        let resume = ["--session", session.to_str().unwrap()];

        let (reply, log) = spawn_with(&home, &mut conn, id, "r", &flags);

        assert_eq!(reply["ok"], json!(true), "{reply}");
        assert_eq!(started_with(&log), [resume]);
        assert_eq!(record_of(&home, id)[field], json!(true), "{field}");

        conn.request_ok(json!({"type": "agent_park", "child_id": id}));
        drop(conn);
        daemon.kill().unwrap();
        daemon.wait().unwrap();
        let _restarted = home.start_daemon();
        let mut conn = home.connect();
        conn.hello_ext("sess-unloaded");
        let (reply, _) = spawn_with(&home, &mut conn, id, "r", &flags);
        assert_eq!(reply["ok"], json!(true), "{reply}");
        assert_eq!(started_with(&log), [resume, resume]);
        assert_eq!(record_of(&home, id)[field], json!(true), "{field}");
    }
}

/// pi may be gone before it has said which file it opened.
#[test]
fn a_child_spawned_from_its_record_keeps_its_file_when_pi_dies_at_once() {
    let home = Home::new("hosted-lost");
    let _daemon = home.start_daemon();
    let session = unloaded_record(&home, "ch_00000a03", json!({"had_turn": true}));
    let mut conn = home.connect();
    conn.hello_ext("sess-unloaded");

    let reply = conn.request(json!({
        "type": "agent_spawn", "child_id": "ch_00000a03", "run_id": "r",
        "name": "worker", "argv": ["python3", "-c", "raise SystemExit(1)"],
        "cwd": "/tmp", "env": task_env(),
    }));

    assert_eq!(reply["ok"], json!(false), "{reply}");
    let failed = poll_until(Duration::from_secs(5), || {
        let record = record_of(&home, "ch_00000a03");
        (record["activity"] == "failed").then_some(record)
    });
    let record = failed.expect("the exit was never recorded");
    assert_eq!(record["session_file"], json!(session), "{record}");
}

/// Step a daemon into its idle exit while there are session files to sweep:
/// the sweep waits for the reconnect grace, the first tick's wait.
fn idle_exit_with_sweep(home: &Home) {
    home.advance("idle", 5_000);
    home.advance("archive-grace", 5_000);
}

/// Where every pi run is shorter than the daemon's first tick, the way out
/// is the only sweep there is.
#[test]
fn an_idle_exit_before_the_first_tick_sweeps_expired_session_files() {
    let home = Home::new("hosted-idle-arch");
    fs::write(
        home.path.join("config.json"),
        r#"{"subagentSessionRetention":"2s"}"#,
    )
    .unwrap();
    let archive = home.path.join("agents/sessions");
    fs::create_dir_all(&archive).unwrap();
    let [claimed, unused] = ["2026_ch_01d1e000.jsonl", "2026_ch_01d1e001.jsonl"].map(|name| {
        let file = archive.join(name);
        fs::write(&file, "{}\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(3_600))
            .unwrap();
        file
    });
    let mut daemon = home.start_daemon();
    home.wait_timer("gc", 10_000);
    drop(open_as_parent(&home, "sess-idle", &claimed));

    idle_exit_with_sweep(&home);
    let exit = wait_child(&mut daemon, Duration::from_secs(15));

    assert!(exit.is_some(), "no idle exit");
    assert!(!unused.exists(), "left in the archive");
    assert!(claimed.exists(), "a user's pi opened it");
}

/// At start no client has had time to say what it has open, so the first
/// archive sweep is the first tick's.
#[test]
fn a_cold_start_deletes_no_archive_before_the_first_tick() {
    let home = Home::new("hosted-cold-archive");
    fs::write(
        home.path.join("config.json"),
        r#"{"subagentSessionRetention":"2s"}"#,
    )
    .unwrap();
    let archive = home.path.join("agents/sessions");
    fs::create_dir_all(&archive).unwrap();
    let [open, unused] = ["2026_ch_0c01d000.jsonl", "2026_ch_0c01d001.jsonl"].map(|name| {
        let file = archive.join(name);
        fs::write(&file, "{}\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(3_600))
            .unwrap();
        file
    });
    let _daemon = home.start_daemon();
    // The startup sweeps are over once the first tick is armed.
    home.wait_timer("gc", 10_000);
    assert!(open.exists() && unused.exists(), "deleted at startup");
    let mut pi = home.connect();
    pi.request_ok(json!({
        "type": "hello", "client_kind": "extension", "session_id": "sess-cold",
        "pi_pid": std::process::id(), "session_file": open,
        "protocol": pi_famulus::proto::PROTOCOL, "extension_version": "test",
    }));
    home.advance("gc", 10_000);
    home.wait_timer("gc", 60_000);
    assert!(open.exists());
    assert!(!unused.exists(), "no sweep on the first tick");
}

fn open_as_parent(home: &Home, session: &str, file: &std::path::Path) -> Conn {
    let mut pi = home.connect();
    pi.request_ok(json!({
        "type": "hello", "client_kind": "extension", "session_id": session,
        "pi_pid": std::process::id(), "session_file": file,
        "protocol": pi_famulus::proto::PROTOCOL, "extension_version": "test",
    }));
    pi
}

fn claimed_set(home: &Home) -> Vec<std::path::PathBuf> {
    fs::read(home.path.join("claimed-sessions.json"))
        .ok()
        .map(|b| serde_json::from_slice(&b).unwrap())
        .unwrap_or_default()
}

/// A user may open a child's session long after the daemon forgot the child.
#[test]
fn opening_a_child_file_without_a_record_claims_it() {
    let home = Home::new("hosted-late-claim");
    fs::write(
        home.path.join("config.json"),
        r#"{"subagentSessionRetention":"0s"}"#,
    )
    .unwrap();
    let _daemon = home.start_daemon();
    let mut cli = home.connect();
    cli.hello_cli();
    home.wait_timer("gc", 10_000);
    let old = |path: &std::path::Path| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "{}\n").unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(3_600))
            .unwrap();
    };
    let archive = home.path.join("agents/sessions");
    let child = archive.join("2026_ch_0c1a1000.jsonl");
    let unopened = archive.join("2026_ch_0c1a1001.jsonl");
    let ordinary = home.path.join("pi/sessions/--w--/2026_0199aaaa.jsonl");
    for file in [&child, &unopened, &ordinary] {
        old(file);
    }

    let mine = open_as_parent(&home, "sess-user", &child);
    let other = open_as_parent(&home, "sess-plain", &ordinary);
    assert_eq!(claimed_set(&home), [child.canonicalize().unwrap()]);
    drop((mine, other));
    let events = home.path.join("sessions/sess-user/events.jsonl");
    let gone = poll_until(Duration::from_secs(5), || {
        fs::read_to_string(&events)
            .ok()?
            .contains("session.disconnect")
            .then_some(())
    });
    assert!(gone.is_some(), "disconnect was never recorded");
    home.advance("gc", 10_000);
    home.wait_timer("gc", 60_000);

    assert!(child.exists(), "a user's file was deleted");
    assert!(!unopened.exists());
}

/// pi writes its session file at the first reply, so a user's pi may say
/// hello with a child's file open before there is one.
#[test]
fn a_child_file_is_claimed_before_it_exists_and_while_it_is_open() {
    let home = Home::new("hosted-early-claim");
    let _daemon = home.start_daemon();
    let mut cli = home.connect();
    cli.hello_cli();
    home.wait_timer("gc", 10_000);
    let root = home.path.canonicalize().unwrap();
    let [written, never] = ["2026_ch_0c1a8000.jsonl", "2026_ch_0c1a8001.jsonl"]
        .map(|name| home.path.join("agents/sessions").join(name));
    let real =
        |file: &std::path::Path| root.join("agents/sessions").join(file.file_name().unwrap());

    let user = open_as_parent(&home, "sess-user", &written);
    let other = open_as_parent(&home, "sess-other", &never);

    assert_eq!(claimed_set(&home), [real(&written), real(&never)]);
    let mut parent = home.connect();
    parent.hello_ext("sess-origin");
    let flags = ["--session", written.to_str().unwrap()];
    let (refused, log) = spawn_with(&home, &mut parent, "ch_0c1a8000", "r", &flags);
    assert_eq!(refused["error"]["code"], "E_FORBIDDEN", "{refused}");
    assert!(started_with(&log).is_empty());

    fs::create_dir_all(written.parent().unwrap()).unwrap();
    fs::write(&written, "{}\n").unwrap();
    home.advance("gc", 10_000);
    home.wait_timer("gc", 60_000);
    assert_eq!(claimed_set(&home), [real(&written), real(&never)]);
    let (refused, _) = spawn_with(&home, &mut parent, "ch_0c1a8000", "r", &flags);
    assert_eq!(refused["error"]["code"], "E_FORBIDDEN", "{refused}");

    drop((user, other));
    for session in ["sess-user", "sess-other"] {
        let events = home.path.join(format!("sessions/{session}/events.jsonl"));
        let gone = poll_until(Duration::from_secs(5), || {
            fs::read_to_string(&events)
                .ok()?
                .contains("session.disconnect")
                .then_some(())
        });
        assert!(gone.is_some(), "{session}: disconnect was never recorded");
    }
    home.advance("gc", 60_000);
    home.wait_timer("gc", 60_000);
    let pruned = poll_until(Duration::from_secs(5), || {
        (claimed_set(&home) == [real(&written)]).then_some(())
    });
    assert!(pruned.is_some(), "{:?}", claimed_set(&home));
}

/// A hosted child reports its own session file in every Hello.
#[test]
fn a_child_naming_its_own_file_claims_nothing() {
    let home = Home::new("hosted-own-file");
    let _daemon = home.start_daemon();
    let mut parent = home.connect();
    parent.hello_ext("sess-own");
    let file = home.path.join("agents/sessions/2026_ch_0c1a2000.jsonl");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "{}\n").unwrap();
    spawn_fake(&home, &mut parent, "ch_0c1a2000");
    let record: Value =
        serde_json::from_slice(&fs::read(home.path.join("agents/ch_0c1a2000.json")).unwrap())
            .unwrap();

    let mut child = home.connect();
    child.request_ok(json!({
        "type": "hello", "client_kind": "extension", "session_id": "pi-child",
        "pi_pid": std::process::id(), "session_file": file,
        "protocol": pi_famulus::proto::PROTOCOL, "extension_version": "test",
        "role": "child", "child_id": "ch_0c1a2000", "token": record["token"],
    }));

    assert!(claimed_set(&home).is_empty());
}

/// A claim protects the file from GC; it does not let two pi processes
/// append to it.
#[test]
fn a_session_file_open_in_a_users_pi_is_not_started_by_its_parent() {
    let home = Home::new("hosted-two-writers");
    let _daemon = home.start_daemon();
    // Only the archive file: no record, and no agent in memory.
    let file = home.path.join("agents/sessions/2026_ch_0c1a3000.jsonl");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "{}\n").unwrap();
    let user = open_as_parent(&home, "sess-user", &file);
    assert_eq!(claimed_set(&home), [file.canonicalize().unwrap()]);
    let mut parent = home.connect();
    parent.hello_ext("sess-origin");
    let path = file.to_str().unwrap().to_string();
    let flags = ["--session", path.as_str()];

    let (refused, log) = spawn_with(&home, &mut parent, "ch_0c1a3000", "r", &flags);

    assert_eq!(refused["ok"], json!(false), "{refused}");
    assert!(refused.to_string().contains("sess-user"), "{refused}");
    assert!(started_with(&log).is_empty(), "a second writer was started");
    assert!(!home.path.join("agents/ch_0c1a3000.json").exists());

    drop(user);
    let accepted = poll_until(Duration::from_secs(5), || {
        let (reply, _) = spawn_with(&home, &mut parent, "ch_0c1a3000", "r", &flags);
        (reply["ok"] == json!(true)).then_some(())
    });
    assert!(accepted.is_some(), "still refused after the user's pi left");
    assert_eq!(started_with(&log), [flags]);
}

/// The child's own report of its file is not a second writer.
#[test]
fn a_child_reporting_its_own_file_does_not_block_its_next_start() {
    let home = Home::new("hosted-own-respawn");
    let _daemon = home.start_daemon();
    let mut parent = home.connect();
    parent.hello_ext("sess-own");
    let file = home.path.join("agents/sessions/2026_ch_0c1a4000.jsonl");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "{}\n").unwrap();
    let path = file.to_str().unwrap().to_string();
    let flags = ["--session", path.as_str()];
    let (reply, log) = spawn_with(&home, &mut parent, "ch_0c1a4000", "r", &flags);
    assert_eq!(reply["ok"], json!(true), "{reply}");
    let record: Value =
        serde_json::from_slice(&fs::read(home.path.join("agents/ch_0c1a4000.json")).unwrap())
            .unwrap();
    let mut child = home.connect();
    child.request_ok(json!({
        "type": "hello", "client_kind": "extension", "session_id": "pi-child",
        "pi_pid": std::process::id(), "session_file": file,
        "protocol": pi_famulus::proto::PROTOCOL, "extension_version": "test",
        "role": "child", "child_id": "ch_0c1a4000", "token": record["token"],
    }));
    parent.request_ok(json!({"type": "agent_park", "child_id": "ch_0c1a4000"}));

    let (reply, _) = spawn_with(&home, &mut parent, "ch_0c1a4000", "r", &flags);

    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(started_with(&log).len(), 2);
}

/// pi starts an empty conversation over a zero-length `--session` file, so
/// one is as lost as a missing one.
#[test]
fn a_child_that_replied_is_not_started_on_an_empty_session_file() {
    let home = Home::new("hosted-empty-r");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-empty");
    let flags = ["--session-id", "ch_00000f66"];
    let (reply, log) = spawn_with(&home, &mut conn, "ch_00000f66", "r", &flags);
    assert_eq!(reply["ok"], json!(true), "{reply}");
    conn.request_ok(json!({
        "type": "agent_input", "child_id": "ch_00000f66", "op": "prompt",
        "text": "hi", "source": "parent",
    }));
    replied(&home, "ch_00000f66");
    conn.request_ok(json!({"type": "agent_park", "child_id": "ch_00000f66"}));
    fs::write(home.path.join("ch_00000f66.jsonl"), "").unwrap();

    let (reply, _) = spawn_with(&home, &mut conn, "ch_00000f66", "r", &flags);

    assert_eq!(reply["ok"], json!(false), "{reply}");
    assert_eq!(started_with(&log), [flags]);
}

#[test]
fn a_child_that_never_replied_is_launched_again_over_an_empty_session_file() {
    let home = Home::new("hosted-empty-n");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-empty");
    let flags = ["--session-id", "ch_00000f77"];
    let (reply, log) = spawn_with(&home, &mut conn, "ch_00000f77", "r", &flags);
    assert_eq!(reply["ok"], json!(true), "{reply}");
    conn.request_ok(json!({"type": "agent_park", "child_id": "ch_00000f77"}));
    fs::write(home.path.join("ch_00000f77.jsonl"), "").unwrap();

    let (reply, _) = spawn_with(&home, &mut conn, "ch_00000f77", "r", &flags);

    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(started_with(&log), [flags, flags]);
}

/// A session file that was recorded but never written is no file to open: a
/// request that names none starts the child anew, one that names it asked for
/// that conversation and is refused.
#[test]
fn a_never_replied_child_starts_fresh_only_if_the_request_names_no_file() {
    let home = Home::new("hosted-lost");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-lost");
    let archive = home.path.join("agents/sessions");
    let alias = home.path.join("alias");
    std::os::unix::fs::symlink(&home.path, &alias).unwrap();
    let mut n = 0;
    for empty in [false, true] {
        for source in ["record", "bare", "field", "argv", "joined", "symlink"] {
            n += 1;
            let id = format!("ch_0105{n:04x}");
            let launch = ["--mode", "rpc", "--session-id", &id, "--name", "n"];
            let (reply, log) = spawn_wrapped(&home, &mut conn, &id, &launch, None);
            assert_eq!(reply["ok"], json!(true), "{reply}");
            conn.request_ok(json!({"type": "agent_park", "child_id": id}));
            let lost = reply["session_file"].as_str().unwrap().to_string();
            if empty {
                fs::write(&lost, "").unwrap();
            }
            let aliased = alias.join(format!("{id}.jsonl"));
            let named = if source == "symlink" {
                aliased.to_str().unwrap()
            } else {
                &lost
            };
            let joined = format!("--session={named}");
            let bare = ["--mode", "rpc", "--name", "n"];
            let split = ["--mode", "rpc", "--session", named, "--name", "n"];
            let (flags, field): (&[&str], _) = match source {
                "record" => (&launch, None),
                "bare" => (&bare, None),
                "field" => (&bare, Some(named)),
                "joined" => (&["--mode", "rpc", &joined, "--name", "n"], None),
                _ => (&split, Some(named)),
            };

            let (reply, _) = spawn_wrapped(&home, &mut conn, &id, flags, field);

            let what = format!("{source}, empty {empty}");
            if !matches!(source, "record" | "bare") {
                assert_eq!(reply["error"]["code"], "E_BAD_REQUEST", "{what}: {reply}");
                assert_eq!(started_with(&log).len(), 1, "{what}");
                continue;
            }
            assert_eq!(reply["ok"], json!(true), "{what}: {reply}");
            let fresh = [
                "--mode",
                "rpc",
                "--session-dir",
                archive.to_str().unwrap(),
                "--session-id",
                &id,
                "--name",
                "n",
            ];
            let expected: &[&str] = if source == "record" { &launch } else { &fresh };
            assert_eq!(started_with(&log).last().unwrap(), expected, "{what}");

            // The daemon's own restart of the parked child finds nothing
            // lost in what it kept.
            conn.request_ok(json!({"type": "agent_park", "child_id": id}));
            let woken = conn.request(json!({
                "type": "agent_input", "child_id": id, "op": "prompt",
                "text": "hi", "source": "parent",
            }));
            assert_eq!(woken["ok"], json!(true), "{what}: {woken}");
            assert_eq!(started_with(&log).len(), 3, "{what}");
            assert_eq!(started_with(&log).last().unwrap(), expected, "{what}");
            conn.request_ok(json!({"type": "agent_park", "child_id": id}));
        }
    }
}

/// Only the lost file is dropped: another one that is there is opened, and a
/// child that has replied is refused whoever names its lost file.
#[test]
fn a_lost_session_file_drops_no_other_name_and_no_conversation() {
    let home = Home::new("hosted-lost-other");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-lost");
    let other = session_at(&home, "2026_ch_0106ffff.jsonl", "{}\n");
    let other_argv = ["--mode", "rpc", "--session", &other, "--name", "n"];
    let mut n = 0;
    for by_field in [true, false] {
        n += 1;
        let id = format!("ch_0106{n:04x}");
        let launch = ["--mode", "rpc", "--session-id", &id, "--name", "n"];
        let (reply, log) = spawn_wrapped(&home, &mut conn, &id, &launch, None);
        assert_eq!(reply["ok"], json!(true), "{reply}");
        conn.request_ok(json!({"type": "agent_park", "child_id": id}));
        let lost = reply["session_file"].as_str().unwrap().to_string();
        let stale = ["--mode", "rpc", "--session", &lost, "--name", "n"];
        let (flags, field) = if by_field {
            (&stale, Some(other.as_str()))
        } else {
            (&other_argv, Some(lost.as_str()))
        };

        let (reply, _) = spawn_wrapped(&home, &mut conn, &id, flags, field);

        assert_eq!(reply["ok"], json!(true), "{reply}");
        assert_eq!(started_with(&log).last().unwrap(), &other_argv);
        conn.request_ok(json!({"type": "agent_park", "child_id": id}));
    }

    let id = "ch_01060009";
    let launch = ["--mode", "rpc", "--session-id", id, "--name", "n"];
    let (reply, log) = spawn_wrapped(&home, &mut conn, id, &launch, None);
    assert_eq!(reply["ok"], json!(true), "{reply}");
    conn.request_ok(json!({
        "type": "agent_input", "child_id": id, "op": "prompt",
        "text": "hi", "source": "parent",
    }));
    replied(&home, id);
    conn.request_ok(json!({"type": "agent_park", "child_id": id}));
    let lost = reply["session_file"].as_str().unwrap().to_string();
    let stale = ["--mode", "rpc", "--session", &lost, "--name", "n"];
    let requests = [
        (&launch, None),
        (&launch, Some(lost.as_str())),
        (&stale, None),
    ];
    for (flags, field) in requests {
        let (reply, _) = spawn_wrapped(&home, &mut conn, id, flags, field);
        assert_eq!(reply["ok"], json!(false), "{reply}");
    }
    assert_eq!(started_with(&log).len(), 1);
}

/// pi reports the path it was given: a symlink to a child's session file is
/// that file, and the daemon must not delete it later.
#[test]
fn a_child_file_opened_through_a_symlink_is_claimed_and_kept() {
    let home = Home::new("hosted-link");
    fs::write(
        home.path.join("config.json"),
        r#"{"subagentSessionRetention":"0s"}"#,
    )
    .unwrap();
    let mut daemon = home.start_daemon();
    let mut cli = home.connect();
    cli.hello_cli();
    home.wait_timer("gc", 10_000);
    let old = |path: &std::path::Path| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "{}\n").unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(61 * 86_400))
            .unwrap();
    };
    let archive = home.path.join("agents/sessions");
    let child = archive.join("2026-01-01_ch_1234abcd.jsonl");
    let unopened = archive.join("2026-01-01_ch_1234abce.jsonl");
    let ordinary = home.path.join("pi/sessions/--w--/2026_0199aaaa.jsonl");
    for file in [&child, &unopened, &ordinary] {
        old(file);
    }
    let alias = home.path.join("favorite.jsonl");
    let plain_alias = home.path.join("plain.jsonl");
    std::os::unix::fs::symlink(&child, &alias).unwrap();
    std::os::unix::fs::symlink(&ordinary, &plain_alias).unwrap();
    let kept = child.canonicalize().unwrap();

    let mine = open_as_parent(&home, "sess-user", &alias);
    let other = open_as_parent(&home, "sess-plain", &plain_alias);
    assert_eq!(claimed_set(&home), std::slice::from_ref(&kept));
    drop((mine, other));
    for session in ["sess-user", "sess-plain"] {
        let events = home.path.join(format!("sessions/{session}/events.jsonl"));
        let gone = poll_until(Duration::from_secs(5), || {
            fs::read_to_string(&events)
                .ok()?
                .contains("session.disconnect")
                .then_some(())
        });
        assert!(gone.is_some(), "{session}: disconnect was never recorded");
    }
    home.advance("gc", 10_000);
    home.wait_timer("gc", 60_000);
    assert!(child.exists(), "a user's file was deleted");
    assert!(!unopened.exists(), "no sweep ran");

    daemon.kill().unwrap();
    daemon.wait().unwrap();
    old(&unopened);
    let _restarted = home.start_daemon();
    home.wait_timer("gc", 10_000);
    home.advance("gc", 10_000);
    home.wait_timer("gc", 60_000);
    assert!(child.exists(), "a user's file was deleted after a restart");
    assert!(!unopened.exists(), "no sweep ran after the restart");
    assert_eq!(claimed_set(&home), [kept]);
}

/// A parked child is the claimer's however it spelled the file.
#[test]
fn a_parked_child_opened_through_a_symlink_is_taken_over() {
    let home = Home::new("hosted-link-take");
    let _daemon = home.start_daemon();
    let mut parent = home.connect();
    parent.hello_ext("sess-parent");
    let spawned = spawn_fake(&home, &mut parent, "ch_c1a1ed01");
    let session = std::path::PathBuf::from(spawned["session_file"].as_str().unwrap());
    fs::write(&session, "{}\n").unwrap();
    parent.request_ok(json!({"type": "agent_park", "child_id": "ch_c1a1ed01"}));
    let alias = home.path.join("favorite.jsonl");
    std::os::unix::fs::symlink(&session, &alias).unwrap();

    let _claimer = open_as_parent(&home, "sess-claimer", &alias);

    let record: Value =
        serde_json::from_slice(&fs::read(home.path.join("agents/ch_c1a1ed01.json")).unwrap())
            .unwrap();
    assert_eq!(record["parent_session"], "sess-claimer", "{record}");
    assert_eq!(record["driver"], "external", "{record}");
}

/// `agent_spawn` of the fake pi behind a wrapper command, as a configured pi
/// command may be: `flags` follow `/usr/bin/env -- python3 <script>`.
fn spawn_wrapped(
    home: &Home,
    conn: &mut Conn,
    child_id: &str,
    flags: &[&str],
    session_file: Option<&str>,
) -> (Value, std::path::PathBuf) {
    let script = home.path.join("fake-pi.py");
    fs::write(&script, FAKE_PI).unwrap();
    let log = home.path.join(format!("{child_id}.argv"));
    let mut env = task_env();
    env["ARGV_LOG"] = json!(log);
    env["FAKE_SESSION_FILE"] = json!(home.path.join(format!("{child_id}.jsonl")));
    let mut argv = vec![
        "/usr/bin/env".to_string(),
        "--".to_string(),
        "python3".to_string(),
        script.display().to_string(),
    ];
    argv.extend(flags.iter().map(|f| f.to_string()));
    let mut request = json!({
        "type": "agent_spawn", "child_id": child_id, "run_id": "r",
        "name": "worker", "argv": argv, "cwd": "/tmp", "env": env,
    });
    if let Some(file) = session_file {
        request["session_file"] = json!(file);
    }
    (conn.request(request), log)
}

fn session_at(home: &Home, name: &str, content: &str) -> String {
    let path = home.path.join("agents/sessions").join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, content).unwrap();
    path.to_str().unwrap().to_string()
}

/// A wrapper's own `--` must not hide pi's `--session` from the daemon.
#[test]
fn a_wrapped_command_is_not_started_on_a_file_open_in_a_users_pi() {
    let home = Home::new("hosted-wrap-open");
    let _daemon = home.start_daemon();
    let path = session_at(&home, "2026_ch_0c1a5000.jsonl", "{}\n");
    let user = open_as_parent(&home, "sess-user", std::path::Path::new(&path));
    let mut parent = home.connect();
    parent.hello_ext("sess-origin");
    let joined = format!("--session={path}");
    let split = ["--mode", "rpc", "--session", &path, "--name", "n"];
    let equals = ["--mode", "rpc", &joined, "--name", "n"];
    let requests = [
        (&split[..], Some(path.as_str())),
        (&split[..], None),
        (&equals[..], None),
    ];

    for (flags, field) in requests {
        let (refused, log) = spawn_wrapped(&home, &mut parent, "ch_0c1a5000", flags, field);
        assert_eq!(
            refused["ok"],
            json!(false),
            "{flags:?} {field:?}: {refused}"
        );
        assert!(refused.to_string().contains("sess-user"), "{refused}");
        assert!(started_with(&log).is_empty(), "a second writer was started");
    }

    drop(user);
    let accepted = poll_until(Duration::from_secs(5), || {
        let (reply, log) = spawn_wrapped(&home, &mut parent, "ch_0c1a5000", &equals, None);
        (reply["ok"] == json!(true)).then_some(log)
    });
    let log = accepted.expect("still refused after the user's pi left");
    assert_eq!(started_with(&log), [split]);
}

/// The record's file outranks what a request names, and the daemon's own
/// `--session` lands on pi, not on the launcher.
#[test]
fn a_wrapped_respawn_opens_the_recorded_file() {
    let home = Home::new("hosted-wrap-rec");
    let _daemon = home.start_daemon();
    let mut parent = home.connect();
    parent.hello_ext("sess-rec");
    let launch = [
        "--mode",
        "rpc",
        "--session-id",
        "ch_0c1a6000",
        "--name",
        "n",
    ];
    let (reply, log) = spawn_wrapped(&home, &mut parent, "ch_0c1a6000", &launch, None);
    assert_eq!(reply["ok"], json!(true), "{reply}");
    let recorded = reply["session_file"].as_str().unwrap().to_string();
    fs::write(&recorded, "{}\n").unwrap();
    let on_record = ["--mode", "rpc", "--session", &recorded, "--name", "n"];
    let other = session_at(&home, "2026_ch_0c1a6001.jsonl", "{}\n");
    let user = open_as_parent(&home, "sess-user", std::path::Path::new(&other));
    let logged = || fs::read_to_string(home.path.join("manager.log")).unwrap_or_default();

    parent.request_ok(json!({"type": "agent_park", "child_id": "ch_0c1a6000"}));
    let (reply, _) = spawn_wrapped(&home, &mut parent, "ch_0c1a6000", &launch, None);
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(started_with(&log).last().unwrap(), &on_record);
    assert!(
        !logged().contains("named another session file"),
        "{}",
        logged()
    );

    // A request naming another conversation: refused as open while a user has
    // it, and as a conflict afterwards. The recorded file never stands in.
    parent.request_ok(json!({"type": "agent_park", "child_id": "ch_0c1a6000"}));
    let asked = ["--mode", "rpc", "--session", &other, "--name", "n"];
    let (refused, _) = spawn_wrapped(&home, &mut parent, "ch_0c1a6000", &asked, Some(&other));
    assert_eq!(refused["error"]["code"], "E_FORBIDDEN", "{refused}");
    drop(user);
    let conflict = poll_until(Duration::from_secs(5), || {
        let (reply, _) = spawn_wrapped(&home, &mut parent, "ch_0c1a6000", &asked, Some(&other));
        (reply["error"]["code"] == "E_BAD_REQUEST").then_some(reply)
    })
    .expect("still refused as open after the user's pi left");
    let message = conflict["error"]["message"].as_str().unwrap();
    assert!(
        message.contains(&other) && message.contains(&recorded),
        "{message}"
    );
    assert_eq!(started_with(&log).len(), 2);

    // A name that holds nothing is no second conversation.
    let nowhere = home.path.join("nowhere.jsonl");
    let nowhere = nowhere.to_str().unwrap();
    let asked = ["--mode", "rpc", "--session", nowhere, "--name", "n"];
    let (reply, _) = spawn_wrapped(&home, &mut parent, "ch_0c1a6000", &asked, Some(nowhere));
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(started_with(&log).last().unwrap(), &on_record);
    let line = logged();
    assert!(
        line.lines().any(|l| l.contains("ch_0c1a6000")
            && l.contains("named another session file")
            && l.contains(nowhere)),
        "{line}"
    );
}

/// Without a record the `session_file` field decides, whatever argv says, and
/// pi is started on the very file that was checked.
#[test]
fn the_session_file_field_outranks_argv() {
    let home = Home::new("hosted-field");
    let _daemon = home.start_daemon();
    let mut parent = home.connect();
    parent.hello_ext("sess-field");
    let a = session_at(&home, "2026_ch_0c1a7000.jsonl", "{}\n");
    let b = session_at(&home, "2026_ch_0c1a7001.jsonl", "{}\n");
    let empty = session_at(&home, "2026_ch_0c1a7002.jsonl", "");
    let flags = ["--mode", "rpc", "--session", &b, "--name", "n"];

    let (refused, log) = spawn_wrapped(&home, &mut parent, "ch_0c1a7002", &flags, Some(&empty));
    assert_eq!(refused["ok"], json!(false), "{refused}");
    assert!(refused.to_string().contains(&empty), "{refused}");
    assert!(started_with(&log).is_empty());

    let (reply, log) = spawn_wrapped(&home, &mut parent, "ch_0c1a7000", &flags, Some(&a));
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(
        started_with(&log),
        [["--mode", "rpc", "--session", &a, "--name", "n"]]
    );
}

/// A turn can get a reply that leaves no text and ends aborted: only
/// `had_turn` then says there is a conversation to lose.
#[test]
fn every_state_report_says_whether_the_child_ever_replied() {
    let home = Home::new("hosted-had-turn");
    let _daemon = home.start_daemon();
    let mut parent = home.connect();
    parent.hello_ext("sess-turn");
    for (child, prompt, replied) in [
        ("ch_0c1a8000", "tool-only-abort", true),
        ("ch_0c1a8001", "no-reply-abort", false),
    ] {
        let spawned = spawn_fake(&home, &mut parent, child);
        parent.request_ok(json!({
            "type": "agent_input", "child_id": child, "op": "prompt",
            "text": prompt, "source": "parent",
        }));
        let found = poll_until(Duration::from_secs(5), || {
            let found = parent.request(json!({"type": "hosted_lookup", "session_id": child}));
            (found["hosted"]["last_settle"] == "aborted").then_some(found)
        })
        .expect("the turn never settled");
        assert_eq!(found["hosted"]["had_turn"], json!(replied), "{found}");
        assert_eq!(found["hosted"]["last_text"], Value::Null, "{found}");
        assert_eq!(spawned["had_turn"], json!(false), "{spawned}");

        // The reply to a spawn of the warm child, and the state event.
        let again = spawn_fake(&home, &mut parent, child);
        assert_eq!(again["had_turn"], json!(replied), "{again}");
        parent.request_ok(json!({"type": "agent_park", "child_id": child}));
        let parked = parent
            .wait_event(Duration::from_secs(5), |event| {
                event["event"] == "agent_state"
                    && event["child_id"] == child
                    && event["residency"] == "parked"
            })
            .expect("no state event for the park");
        assert_eq!(parked["had_turn"], json!(replied), "{parked}");

        let file = spawned["session_file"].as_str().unwrap();
        let mut reader = home.connect();
        let hello = reader.request_ok(json!({
            "type": "hello", "client_kind": "extension", "session_id": child,
            "pi_pid": std::process::id(), "session_file": file,
            "protocol": pi_famulus::proto::PROTOCOL, "extension_version": "test",
        }));
        assert_eq!(hello["hosted"]["had_turn"], json!(replied), "{hello}");
    }
}

/// The extension trims finished records of children that `warm_agents` does
/// not list, so it must hold every child the daemon runs or is bringing up.
#[test]
fn warm_agents_lists_every_child_that_is_live_or_being_brought_up() {
    let home = Home::new("hosted-warm-list");
    let _daemon = home.start_daemon();
    let mut parent = home.connect();
    parent.hello_ext("sess-list");
    let mut cli = home.connect();
    cli.hello_cli();
    let script = home.path.join("fake-pi.py");
    fs::write(&script, FAKE_PI).unwrap();
    let starting = home.path.join("hold-state");
    let working = home.path.join("late-turn");
    let mut env = task_env();
    env["FAKE_SESSION_FILE"] = json!(home.path.join("ch_0c1a9000.jsonl"));
    env["HOLD_STATE"] = json!(starting);
    env["LATE_TURN"] = json!(working);
    parent.request_ok(json!({
        "type": "agent_spawn", "child_id": "ch_0c1a9000", "run_id": "r",
        "name": "worker", "argv": ["python3", script], "cwd": "/tmp", "env": env,
    }));
    let mut listed = || {
        let status = cli.request_ok(json!({"type": "status"}));
        status["warm_agents"] == json!(["ch_0c1a9000"])
    };
    let mut lookup = home.connect();
    lookup.hello_cli();
    let mut activity = |wanted: &str| {
        poll_until(Duration::from_secs(10), || {
            let found =
                lookup.request(json!({"type": "hosted_lookup", "session_id": "ch_0c1a9000"}));
            (found["hosted"]["activity"] == wanted).then_some(found)
        })
        .unwrap_or_else(|| panic!("never {wanted}"))
    };
    let held = |gate: &std::path::Path| {
        let marker = std::path::PathBuf::from(format!("{}.held", gate.display()));
        poll_until(Duration::from_secs(10), || marker.exists().then_some(()))
            .unwrap_or_else(|| panic!("{} was never reached", gate.display()))
    };

    parent.request_ok(json!({"type": "agent_park", "child_id": "ch_0c1a9000"}));
    activity("idle");
    assert!(!listed(), "a parked, idle child");

    // Resumed: listed before the handshake is over.
    fs::write(&starting, "").unwrap();
    std::thread::scope(|scope| {
        let resume = scope.spawn(|| {
            let mut conn = home.connect();
            conn.hello_cli();
            conn.request_ok(json!({
                "type": "agent_input", "child_id": "ch_0c1a9000", "op": "get_entries",
                "text": "", "source": "parent",
            }))
        });
        held(&starting);
        assert!(listed(), "a child being resumed");
        fs::remove_file(&starting).unwrap();
        resume.join().unwrap();
    });

    // Parked while its process goes on working: still live.
    fs::write(&working, "").unwrap();
    parent.request_ok(json!({"type": "agent_park", "child_id": "ch_0c1a9000"}));
    held(&working);
    assert_eq!(activity("running")["hosted"]["residency"], "parked");
    assert!(listed(), "a parked child with a turn under way");
    fs::remove_file(&working).unwrap();
    activity("idle");
    assert!(!listed(), "its process is done");
}

// --- what a prompt assumes of the child's conversation ---

const ARGV_OF_LAUNCH: [&str; 6] = ["--mode", "rpc", "--session-id", "ch", "--name", "n"];

/// An `agent_spawn` of the fake pi saying `conversation`.
fn spawn_saying(
    home: &Home,
    conn: &mut Conn,
    child_id: &str,
    flags: &[&str],
    session_file: Option<&str>,
    conversation: Option<&str>,
) -> (Value, std::path::PathBuf) {
    let script = home.path.join("fake-pi.py");
    fs::write(&script, FAKE_PI).unwrap();
    let log = home.path.join(format!("{child_id}.argv"));
    let mut env = task_env();
    env["ARGV_LOG"] = json!(log);
    env["FAKE_SESSION_FILE"] = json!(home.path.join(format!("{child_id}.jsonl")));
    let mut argv = vec!["python3".to_string(), script.display().to_string()];
    argv.extend(flags.iter().map(|f| f.to_string()));
    let mut request = json!({
        "type": "agent_spawn", "child_id": child_id, "run_id": "r",
        "name": "worker", "argv": argv, "cwd": "/tmp", "env": env,
    });
    if let Some(file) = session_file {
        request["session_file"] = json!(file);
    }
    if let Some(conversation) = conversation {
        request["conversation"] = json!(conversation);
    }
    (conn.request(request), log)
}

fn prompt(conn: &mut Conn, child_id: &str, text: &str, conversation: Option<&str>) -> Value {
    let mut request = json!({
        "type": "agent_input", "child_id": child_id, "op": "prompt",
        "text": text, "source": "parent",
    });
    if let Some(conversation) = conversation {
        request["conversation"] = json!(conversation);
    }
    conn.request(request)
}

fn launch_of(id: &str) -> Vec<&str> {
    let mut flags = ARGV_OF_LAUNCH.to_vec();
    flags[3] = id;
    flags
}

/// The record but for what the exit of a parked process stamps.
fn stable_record(home: &Home, id: &str) -> Value {
    let mut record = record_of(home, id);
    record.as_object_mut().unwrap().remove("idle_since");
    record
}

/// A child the daemon knows, parked, that never replied: its recorded file
/// was never written. Returns that file.
fn parked_never_replied(
    home: &Home,
    conn: &mut Conn,
    id: &str,
    flags: &[&str],
) -> (String, std::path::PathBuf) {
    let (reply, log) = spawn_saying(home, conn, id, flags, None, None);
    assert_eq!(reply["ok"], json!(true), "{reply}");
    conn.request_ok(json!({"type": "agent_park", "child_id": id}));
    (reply["session_file"].as_str().unwrap().to_string(), log)
}

fn code(reply: &Value) -> &str {
    reply["error"]["code"].as_str().unwrap_or("accepted")
}

fn assert_refused(reply: &Value, wanted: &str) {
    assert_eq!(code(reply), wanted, "{reply}");
}

#[test]
fn a_prompt_that_needs_the_conversation_never_starts_a_fresh_one() {
    let home = Home::new("conv-required-lost");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-conv");

    // The extension saw the file and planned a resume; it is gone on arrival.
    let id = "ch_02000001";
    let session = home.path.join(format!("{id}.jsonl"));
    let resume = ["--mode", "rpc", "--session", session.to_str().unwrap()];
    fs::write(&session, "{}\n").unwrap();
    let (reply, log) = spawn_saying(&home, &mut conn, id, &launch_of(id), None, None);
    assert_eq!(reply["ok"], json!(true), "{reply}");
    conn.request_ok(json!({"type": "agent_park", "child_id": id}));
    fs::remove_file(&session).unwrap();
    let before = stable_record(&home, id);

    let (reply, _) = spawn_saying(
        &home,
        &mut conn,
        id,
        &resume,
        session.to_str(),
        Some("required"),
    );
    assert_refused(&reply, "E_NO_SESSION");
    let (reply, _) = spawn_saying(&home, &mut conn, id, &launch_of(id), None, Some("required"));
    assert_refused(&reply, "E_NO_SESSION");
    assert_refused(
        &prompt(&mut conn, id, "more", Some("required")),
        "E_NO_SESSION",
    );
    assert_eq!(started_with(&log).len(), 1);
    assert_eq!(stable_record(&home, id), before);
}

#[test]
fn a_prompt_reaches_a_live_child_only_if_its_conversation_is_as_assumed() {
    let home = Home::new("conv-live");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-conv");
    let id = "ch_02000002";
    let (reply, log) = spawn_saying(&home, &mut conn, id, &launch_of(id), None, Some("fresh"));
    assert_eq!(reply["ok"], json!(true), "{reply}");

    // A brand new process has been given nothing, however warm it is.
    assert_refused(
        &prompt(&mut conn, id, "steer", Some("required")),
        "E_NO_SESSION",
    );
    let (reply, _) = spawn_saying(&home, &mut conn, id, &launch_of(id), None, Some("required"));
    assert_refused(&reply, "E_NO_SESSION");
    // Asking it a question gives it nothing either.
    conn.request_ok(json!({
        "type": "agent_input", "child_id": id, "op": "get_state", "source": "parent",
    }));

    let reply = prompt(&mut conn, id, "no-reply-abort", Some("fresh"));
    assert_eq!(reply["ok"], json!(true), "{reply}");
    // Given once: not again, and everything else may now follow.
    assert_refused(
        &prompt(&mut conn, id, "task", Some("fresh")),
        "E_SESSION_EXISTS",
    );
    let (reply, _) = spawn_saying(&home, &mut conn, id, &launch_of(id), None, Some("fresh"));
    assert_refused(&reply, "E_SESSION_EXISTS");
    let reply = prompt(&mut conn, id, "steer", Some("required"));
    assert_eq!(reply["ok"], json!(true), "{reply}");
    let (reply, _) = spawn_saying(&home, &mut conn, id, &launch_of(id), None, Some("required"));
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(started_with(&log).len(), 1);
}

#[test]
fn a_first_turn_still_in_flight_is_not_given_the_task_again() {
    let home = Home::new("conv-in-flight");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-conv");
    let (_, abort_file, _) = spawn_busy(&home, &mut conn, "ch_02000003");

    let reply = prompt(&mut conn, "ch_02000003", "task", Some("fresh"));

    assert_refused(&reply, "E_SESSION_EXISTS");
    conn.request_ok(json!({
        "type": "agent_input", "child_id": "ch_02000003", "op": "abort", "source": "parent",
    }));
    assert!(abort_file.exists());
}

#[test]
fn a_fresh_prompt_starts_a_parked_child_that_never_replied() {
    let home = Home::new("conv-fresh");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-conv");
    let archive = home.path.join("agents/sessions");
    let fresh = |id: &str| {
        [
            "--mode",
            "rpc",
            "--session-dir",
            archive.to_str().unwrap(),
            "--session-id",
            id,
        ]
        .map(String::from)
    };

    // By input: the daemon's own restart, over the resume it had kept.
    let id = "ch_02000004";
    let session = home.path.join(format!("{id}.jsonl"));
    fs::write(&session, "{}\n").unwrap();
    let resume = ["--mode", "rpc", "--session", session.to_str().unwrap()];
    let (_, log) = parked_never_replied(&home, &mut conn, id, &resume);
    fs::remove_file(&session).unwrap();
    let reply = prompt(&mut conn, id, "task", Some("fresh"));
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(reply["disposition"], "started", "{reply}");
    assert_eq!(started_with(&log).last().unwrap(), &fresh(id));

    // By spawn, from a command with no session flag of its own.
    let id = "ch_02000005";
    let bare = ["--mode", "rpc"];
    let (_, log) = parked_never_replied(&home, &mut conn, id, &bare);
    let (reply, _) = spawn_saying(&home, &mut conn, id, &bare, None, Some("fresh"));
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(started_with(&log).last().unwrap(), &fresh(id));
    let reply = prompt(&mut conn, id, "task", Some("fresh"));
    assert_eq!(reply["ok"], json!(true), "{reply}");
}

#[test]
fn a_fresh_prompt_is_refused_where_a_conversation_is_or_may_be() {
    let home = Home::new("conv-history");
    // A turn and no file on record is history too.
    let id = "ch_02000006";
    unloaded_record(&home, id, json!({"had_turn": true, "session_file": null}));
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-unloaded");
    let (reply, log) = spawn_saying(&home, &mut conn, id, &launch_of(id), None, Some("fresh"));
    assert_refused(&reply, "E_SESSION_EXISTS");
    assert_refused(
        &prompt(&mut conn, id, "task", Some("fresh")),
        "E_SESSION_EXISTS",
    );
    let (reply, _) = spawn_saying(&home, &mut conn, id, &launch_of(id), None, Some("required"));
    assert_refused(&reply, "E_NO_SESSION");
    assert!(started_with(&log).is_empty());

    // The file appeared after the caller planned.
    let id = "ch_02000007";
    let (lost, log) = parked_never_replied(&home, &mut conn, id, &launch_of(id));
    fs::write(&lost, "{}\n").unwrap();
    let before = stable_record(&home, id);
    let (reply, _) = spawn_saying(&home, &mut conn, id, &launch_of(id), None, Some("fresh"));
    assert_refused(&reply, "E_SESSION_EXISTS");
    assert_refused(
        &prompt(&mut conn, id, "task", Some("fresh")),
        "E_SESSION_EXISTS",
    );
    assert_eq!(started_with(&log).len(), 1);
    assert_eq!(stable_record(&home, id), before);

    // A directory where the file would be proves nothing either way.
    fs::remove_file(&lost).unwrap();
    fs::create_dir(&lost).unwrap();
    for conversation in [Some("fresh"), Some("required"), None] {
        let (reply, _) = spawn_saying(&home, &mut conn, id, &launch_of(id), None, conversation);
        assert_refused(&reply, "E_BAD_REQUEST");
        assert!(reply.to_string().contains("cannot tell"), "{reply}");
    }
    assert_refused(
        &prompt(&mut conn, id, "task", Some("fresh")),
        "E_BAD_REQUEST",
    );
    assert_eq!(started_with(&log).len(), 1);

    let (reply, _) = spawn_saying(
        &home,
        &mut conn,
        id,
        &["--mode", "rpc"],
        Some("/tmp/x.jsonl"),
        Some("fresh"),
    );
    assert_refused(&reply, "E_BAD_REQUEST");
}

#[test]
fn a_recorded_file_that_cannot_be_looked_at_is_not_taken_for_missing() {
    use std::os::unix::fs::PermissionsExt;
    // SAFETY: reads the caller's id.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let home = Home::new("conv-unreadable");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-conv");
    let id = "ch_02000008";
    let (_, log) = parked_never_replied(&home, &mut conn, id, &launch_of(id));
    let closed = home.path.join("closed");
    fs::create_dir(&closed).unwrap();
    let mut record = record_of(&home, id);
    let hidden = "ch_02000009";
    record["child_id"] = json!(hidden);
    record["session_file"] = json!(closed.join("a.jsonl"));
    fs::write(
        home.path.join(format!("agents/{hidden}.json")),
        record.to_string(),
    )
    .unwrap();
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o0)).unwrap();

    let (reply, hidden_log) = spawn_saying(
        &home,
        &mut conn,
        hidden,
        &launch_of(hidden),
        None,
        Some("fresh"),
    );
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).unwrap();

    assert_refused(&reply, "E_BAD_REQUEST");
    assert!(started_with(&hidden_log).is_empty());
    assert_eq!(started_with(&log).len(), 1);
}

/// An older extension says nothing: the form of its request decides, but for
/// names only the daemon still holds.
#[test]
fn a_request_without_the_field_is_judged_by_its_form() {
    let home = Home::new("conv-unsaid");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-conv");
    let id = "ch_02000010";
    let (lost, log) = parked_never_replied(&home, &mut conn, id, &launch_of(id));
    let resume = ["--mode", "rpc", "--session", &lost];

    let (reply, _) = spawn_saying(&home, &mut conn, id, &resume, Some(&lost), None);
    assert_refused(&reply, "E_BAD_REQUEST");
    let (reply, _) = spawn_saying(&home, &mut conn, id, &resume, None, None);
    assert_refused(&reply, "E_BAD_REQUEST");
    assert_eq!(started_with(&log).len(), 1);

    let (reply, _) = spawn_saying(&home, &mut conn, id, &launch_of(id), None, None);
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(started_with(&log).last().unwrap(), &launch_of(id));

    // The stored command and the stored field name the lost file: a message
    // alone does not fail for them.
    let id = "ch_02000011";
    let session = home.path.join(format!("{id}.jsonl"));
    fs::write(&session, "{}\n").unwrap();
    let resume = ["--mode", "rpc", "--session", session.to_str().unwrap()];
    let (reply, log) = spawn_saying(&home, &mut conn, id, &resume, session.to_str(), None);
    assert_eq!(reply["ok"], json!(true), "{reply}");
    conn.request_ok(json!({"type": "agent_park", "child_id": id}));
    fs::remove_file(&session).unwrap();
    let reply = prompt(&mut conn, id, "hi", None);
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert!(
        started_with(&log)
            .last()
            .unwrap()
            .contains(&"--session-id".to_string()),
        "{:?}",
        started_with(&log)
    );
}

#[test]
fn an_unknown_conversation_value_is_refused() {
    let home = Home::new("conv-unknown");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-conv");
    let id = "ch_02000012";
    for value in ["resume", ""] {
        let (reply, log) = spawn_saying(&home, &mut conn, id, &launch_of(id), None, Some(value));
        assert_refused(&reply, "E_BAD_REQUEST");
        assert!(started_with(&log).is_empty());
    }
    let (reply, log) = spawn_saying(&home, &mut conn, id, &launch_of(id), None, None);
    assert_eq!(reply["ok"], json!(true), "{reply}");
    conn.request_ok(json!({"type": "agent_park", "child_id": id}));
    assert_refused(&prompt(&mut conn, id, "hi", Some("Fresh")), "E_BAD_REQUEST");
    assert_eq!(started_with(&log).len(), 1);
}

/// A user's pi has the file open before it is written: refused as open, before
/// any name is dropped, whatever the caller says it assumes.
#[test]
fn an_open_file_is_refused_first_whatever_the_prompt_assumes() {
    let home = Home::new("conv-open");
    let ids = ["ch_02000013", "ch_02000014"];
    // Not loaded in memory when the user opens it, and not written.
    let lost = |id: &str| home.path.join(format!("agents/sessions/2026_{id}.jsonl"));
    fs::create_dir_all(home.path.join("agents/sessions")).unwrap();
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-conv");
    for id in ids {
        unloaded_record(
            &home,
            id,
            json!({"had_turn": false, "session_file": lost(id)}),
        );
    }
    let _users: Vec<Conn> = ids
        .iter()
        .map(|id| open_as_parent(&home, &format!("user-{id}"), &lost(id)))
        .collect();
    let id = ids[0];
    let file = lost(id);
    let file = file.to_str().unwrap();
    for conversation in [Some("required"), Some("fresh"), None] {
        let naming = ["--mode", "rpc", "--session", file];
        for (flags, field) in [(&naming[..], Some(file)), (&naming[..], None)] {
            let (reply, log) = spawn_saying(&home, &mut conn, id, flags, field, conversation);
            assert_refused(&reply, "E_FORBIDDEN");
            assert!(started_with(&log).is_empty(), "a second writer was started");
        }
        let (reply, log) = spawn_saying(&home, &mut conn, id, &launch_of(id), None, conversation);
        assert_refused(&reply, "E_FORBIDDEN");
        assert!(started_with(&log).is_empty(), "a second writer was started");
    }

    // A parked child in memory, by input.
    let id = "ch_02000015";
    let (lost, log) = parked_never_replied(&home, &mut conn, id, &launch_of(id));
    let mut pi = home.connect();
    // Not a claim: the child stays its parent's to drive.
    pi.request_ok(json!({
        "type": "hello", "client_kind": "cli", "session_id": "user-cli",
        "pi_pid": std::process::id(), "session_file": lost,
        "protocol": pi_famulus::proto::PROTOCOL, "extension_version": "test",
    }));
    for conversation in [Some("required"), Some("fresh"), None] {
        let reply = prompt(&mut conn, id, "task", conversation);
        assert_refused(&reply, "E_FORBIDDEN");
    }
    assert_eq!(started_with(&log).len(), 1);
}

/// Two names are one conversation only if they lead to one file: its own, or
/// the archive's once nothing usable is where it was.
#[test]
fn a_migrated_counterpart_is_the_same_conversation_only_without_another_original() {
    let home = Home::new("conv-counterpart");
    let id = "ch_02000016";
    let moved = home.path.join(format!("agents/sessions/2026_{id}.jsonl"));
    let original = home.path.join(format!("2026_{id}.jsonl"));
    fs::create_dir_all(moved.parent().unwrap()).unwrap();
    fs::write(&moved, "{\"recorded\":1}\n").unwrap();
    fs::write(&original, "{\"other\":1}\n").unwrap();
    unloaded_record(&home, id, json!({"had_turn": true, "session_file": moved}));
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-unloaded");
    let original = original.to_str().unwrap();
    let resume = ["--mode", "rpc", "--session", original];

    for conversation in [Some("required"), None] {
        let (reply, log) =
            spawn_saying(&home, &mut conn, id, &resume, Some(original), conversation);
        assert_refused(&reply, "E_BAD_REQUEST");
        let message = reply["error"]["message"].as_str().unwrap();
        assert!(
            message.contains(original) && message.contains(moved.to_str().unwrap()),
            "{message}"
        );
        assert!(started_with(&log).is_empty());
    }

    fs::remove_file(original).unwrap();
    let (reply, log) = spawn_saying(
        &home,
        &mut conn,
        id,
        &resume,
        Some(original),
        Some("required"),
    );
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(
        started_with(&log),
        [["--mode", "rpc", "--session", moved.to_str().unwrap()]]
    );
}

#[test]
fn a_lost_conversation_is_not_replaced_by_another_file_that_is_named() {
    let home = Home::new("conv-lost-replied");
    let id = "ch_02000017";
    let other = session_at(&home, "2026_ch_0200ffff.jsonl", "{}\n");
    let session = unloaded_record(&home, id, json!({"had_turn": true}));
    fs::remove_file(session).unwrap();
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-unloaded");
    let resume = ["--mode", "rpc", "--session", &other];

    for (conversation, wanted) in [(Some("required"), "E_NO_SESSION"), (None, "E_BAD_REQUEST")] {
        let (reply, log) = spawn_saying(&home, &mut conn, id, &resume, Some(&other), conversation);
        assert_refused(&reply, wanted);
        assert!(started_with(&log).is_empty());
    }
}

/// A start that drops a lost name and then fails leaves none of it behind.
#[test]
fn a_failed_start_keeps_no_dropped_file() {
    let home = Home::new("conv-failed");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-conv");
    let id = "ch_02000018";
    let (lost, _) = parked_never_replied(&home, &mut conn, id, &launch_of(id));

    let reply = conn.request(json!({
        "type": "agent_spawn", "child_id": id, "run_id": "r", "name": "worker",
        "argv": ["/nonexistent/pi"], "cwd": "/tmp", "env": task_env(),
    }));

    assert_eq!(reply["ok"], json!(false), "{reply}");
    let found = conn.request_ok(json!({"type": "hosted_lookup", "session_file": lost}));
    assert_eq!(found["hosted"], Value::Null, "{found}");
    let found = conn.request_ok(json!({"type": "hosted_lookup", "session_id": id}));
    assert_eq!(found["hosted"]["session_file"], Value::Null, "{found}");
}

/// An `agent_spawn` of a fake pi that says nothing until `gate` is removed.
fn held_spawn(home: &Home, id: &str, gate: &std::path::Path, extra: Value) -> Value {
    let script = home.path.join("fake-pi.py");
    fs::write(&script, FAKE_PI).unwrap();
    let mut env = task_env();
    env["FAKE_SESSION_FILE"] = json!(home.path.join(format!("{id}.jsonl")));
    env["HOLD_STATE"] = json!(gate);
    for (key, value) in extra.as_object().unwrap() {
        env[key] = value.clone();
    }
    json!({
        "type": "agent_spawn", "child_id": id, "run_id": "r", "name": "worker",
        "argv": ["python3", script], "cwd": "/tmp", "env": env,
    })
}

/// Ask on a connection of its own: the answer waits for the held child.
fn ask(home: &Home, request: Value) -> Value {
    let mut conn = home.connect();
    conn.hello_cli();
    conn.try_request(request, Duration::from_secs(30))
        .expect("no reply")
}

fn wait_held(gate: &std::path::Path) {
    let held = std::path::PathBuf::from(format!("{}.held", gate.display()));
    poll_until(Duration::from_secs(10), || held.exists().then_some(()))
        .expect("the child was never asked for its state");
}

/// Park the child and start it again while its first process has not said its
/// state: whatever that start does afterwards is not done to the new one.
#[test]
fn a_replaced_start_leaves_the_new_process_alone() {
    let home = Home::new("start-replaced");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-start");
    let mut cli = home.connect();
    cli.hello_cli();
    let id = "ch_03000001";
    let gate = home.path.join("hold");
    let spawn = held_spawn(&home, id, &gate, json!({}));
    let second = held_spawn(&home, id, &home.path.join("no-gate"), json!({}));
    fs::write(&gate, "").unwrap();

    let (first, started) = std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            let mut conn = home.connect();
            conn.hello_ext("sess-first");
            conn.try_request(spawn.clone(), Duration::from_secs(30))
                .expect("no reply")
        });
        wait_held(&gate);
        cli.request_ok(json!({"type": "agent_park", "child_id": id}));
        let started = conn.request_ok(second.clone());
        (first.join().unwrap(), started)
    });
    fs::remove_file(&gate).unwrap();

    assert_eq!(first["ok"], json!(false), "{first}");
    let pid = started["pid"].as_u64().unwrap() as u32;
    let found = conn.request_ok(json!({"type": "hosted_lookup", "session_id": id}));
    assert_eq!(found["hosted"]["residency"], "warm", "{found}");
    assert_eq!(found["hosted"]["activity"], "idle", "{found}");
    assert!(pid_alive(pid), "the new process was signalled");
    let reply = prompt(&mut conn, id, "hi", None);
    assert_eq!(reply["ok"], json!(true), "{reply}");
}

/// Parked and claimed by a user's pi while it was starting, then gone before
/// it said its state: it stays the user's.
#[test]
fn a_start_that_fails_after_a_claim_keeps_the_claim() {
    let home = Home::new("start-claimed");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-start");
    let mut cli = home.connect();
    cli.hello_cli();
    let id = "ch_03000002";
    let gate = home.path.join("hold");
    let session = home.path.join(format!("{id}.jsonl"));
    fs::write(&session, "{}\n").unwrap();
    conn.request_ok(held_spawn(&home, id, &gate, json!({})));
    conn.request_ok(json!({"type": "agent_park", "child_id": id}));
    let failing = held_spawn(&home, id, &gate, json!({"FAIL_STATE": "1"}));
    fs::write(&gate, "").unwrap();

    let (reply, user) = std::thread::scope(|scope| {
        let start = scope.spawn(|| {
            let mut conn = home.connect();
            conn.hello_ext("sess-failing");
            conn.try_request(failing.clone(), Duration::from_secs(30))
                .expect("no reply")
        });
        wait_held(&gate);
        cli.request_ok(json!({"type": "agent_park", "child_id": id}));
        let user = open_as_parent(&home, "sess-user", &session);
        fs::remove_file(&gate).unwrap();
        (start.join().unwrap(), user)
    });

    assert_eq!(reply["ok"], json!(false), "{reply}");
    let record = record_of(&home, id);
    assert_eq!(record["driver"], "external", "{record}");
    assert_eq!(record["claimed"], json!(true), "{record}");
    let found = conn.request_ok(json!({"type": "hosted_lookup", "session_id": id}));
    assert_eq!(found["hosted"]["residency"], "parked", "{found}");
    assert_eq!(found["hosted"]["driver"], "external", "{found}");
    let refused = conn.request(held_spawn(&home, id, &gate, json!({})));
    assert_eq!(refused["error"]["code"], "E_FORBIDDEN", "{refused}");
    assert_refused(&prompt(&mut cli, id, "hi", None), "E_FORBIDDEN");
    drop(user);
}

/// A park and respawn while the daemon is still bringing the child up.
#[test]
fn input_is_not_sent_to_a_process_that_replaced_the_one_it_woke() {
    let home = Home::new("conv-swap");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-conv");
    let mut cli = home.connect();
    cli.hello_cli();
    for (id, conversation) in [("ch_03000003", "required"), ("ch_03000004", "fresh")] {
        let gate = home.path.join(format!("{id}.hold"));
        if conversation == "required" {
            fs::write(home.path.join(format!("{id}.jsonl")), "{}\n").unwrap();
        }
        let spawn = held_spawn(&home, id, &gate, json!({}));
        conn.request_ok(spawn.clone());
        conn.request_ok(json!({"type": "agent_park", "child_id": id}));
        fs::write(&gate, "").unwrap();
        let reply = std::thread::scope(|scope| {
            let input = scope.spawn(|| {
                ask(
                    &home,
                    json!({
                        "type": "agent_input", "child_id": id, "op": "prompt",
                        "text": "hi", "source": "parent", "conversation": conversation,
                    }),
                )
            });
            wait_held(&gate);
            cli.request_ok(json!({"type": "agent_park", "child_id": id}));
            conn.request_ok(held_spawn(&home, id, &home.path.join("no-gate"), json!({})));
            input.join().unwrap()
        });
        fs::remove_file(&gate).unwrap();
        assert_eq!(reply["ok"], json!(false), "{conversation}: {reply}");
        let found = conn.request_ok(json!({"type": "hosted_lookup", "session_id": id}));
        assert_eq!(found["hosted"]["residency"], "warm", "{found}");
        assert_eq!(found["hosted"]["last_text"], Value::Null, "{found}");
    }
}

/// The extension sends the field with every `agent_input`: it says nothing
/// about an op that puts nothing into the conversation.
#[test]
fn only_an_op_that_adds_to_the_conversation_is_held_to_the_field() {
    let home = Home::new("conv-ops");
    let _daemon = home.start_daemon();
    let mut conn = home.connect();
    conn.hello_ext("sess-conv");
    let id = "ch_03000005";
    let (reply, log) = spawn_saying(&home, &mut conn, id, &launch_of(id), None, Some("fresh"));
    assert_eq!(reply["ok"], json!(true), "{reply}");
    let input = |conn: &mut Conn, op: &str, conversation: &str| {
        conn.request(json!({
            "type": "agent_input", "child_id": id, "op": op, "text": "x",
            "source": "parent", "conversation": conversation,
        }))
    };
    let reads = [
        "get_state",
        "get_entries",
        "get_session_stats",
        "get_last_assistant_text",
        "abort",
        "clear_queue",
        "set_steering_mode",
    ];

    for op in reads {
        let reply = input(&mut conn, op, "required");
        assert_eq!(reply["ok"], json!(true), "{op}: {reply}");
    }
    // What is not known to add nothing is taken to add something.
    for op in ["prompt", "prompt_steer", "prompt_follow", "follow_up"] {
        assert_refused(&input(&mut conn, op, "required"), "E_NO_SESSION");
    }

    // A read warms a parked child as it did before, whatever the field says.
    conn.request_ok(json!({"type": "agent_park", "child_id": id}));
    let reply = input(&mut conn, "get_entries", "required");
    assert_eq!(reply["ok"], json!(true), "{reply}");
    assert_eq!(started_with(&log).len(), 2);
    // It gave the new process nothing: the task may still follow, once.
    let reply = input(&mut conn, "prompt", "fresh");
    assert_eq!(reply["ok"], json!(true), "{reply}");
    let reply = input(&mut conn, "get_state", "fresh");
    assert_eq!(reply["ok"], json!(true), "{reply}");
}

/// A session file last written longer ago than the default retention.
fn write_expired(path: &std::path::Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, "{}\n").unwrap();
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(61 * 86_400))
        .unwrap();
}

/// `alias -> mid -> real`, relative targets, in the archive; `real` is not
/// written yet.
fn chain_in_archive(home: &Home, id: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let archive = home.path.join("agents/sessions");
    fs::create_dir_all(&archive).unwrap();
    let real = archive.join(format!("real_{id}.jsonl"));
    let mid = home.path.join("mid.jsonl");
    let alias = archive.join("alias.jsonl");
    std::os::unix::fs::symlink(format!("agents/sessions/real_{id}.jsonl"), &mid).unwrap();
    std::os::unix::fs::symlink("../../mid.jsonl", &alias).unwrap();
    (alias, real)
}

#[test]
fn a_claim_through_a_dangling_link_keeps_the_file_on_the_regular_sweep() {
    let home = Home::new("link-dangling");
    let _daemon = home.start_daemon();
    let mut cli = home.connect();
    cli.hello_cli();
    home.wait_timer("gc", 10_000);
    let id = "ch_0400000a";
    let (alias, real) = chain_in_archive(&home, id);
    let unused = home.path.join("agents/sessions/2026_ch_0400000b.jsonl");

    let _user = open_as_parent(&home, "sess-user", &alias);
    write_expired(&real);
    write_expired(&unused);
    let mut parent = home.connect();
    parent.hello_ext("sess-origin");
    let flags = ["--mode", "rpc", "--session", real.to_str().unwrap()];
    let (refused, log) = spawn_saying(&home, &mut parent, id, &flags, None, None);
    assert_refused(&refused, "E_FORBIDDEN");
    assert!(started_with(&log).is_empty());
    home.advance("gc", 10_000);
    home.wait_timer("gc", 60_000);

    assert!(!unused.exists(), "no sweep ran");
    assert!(real.exists(), "a file a user's pi has open was deleted");
}

#[test]
fn a_claim_through_a_dangling_link_keeps_the_file_on_the_idle_sweep() {
    let home = Home::new("link-idle");
    let mut daemon = home.start_daemon();
    home.wait_timer("gc", 10_000);
    let (alias, real) = chain_in_archive(&home, "ch_0400000c");
    let unused = home.path.join("agents/sessions/2026_ch_0400000d.jsonl");

    let user = open_as_parent(&home, "sess-user", &alias);
    write_expired(&real);
    write_expired(&unused);
    drop(user);
    idle_exit_with_sweep(&home);
    let exit = wait_child(&mut daemon, Duration::from_secs(30));

    assert!(exit.is_some(), "no idle exit");
    assert!(!unused.exists(), "no sweep ran");
    assert!(real.exists(), "a user's file was deleted");
}

/// Where a link leads cannot always be told: then nothing is removed.
#[test]
fn a_link_that_cannot_be_followed_stops_every_removal() {
    let home = Home::new("link-loop");
    let _daemon = home.start_daemon();
    let mut cli = home.connect();
    cli.hello_cli();
    home.wait_timer("gc", 10_000);
    let unused = home.path.join("agents/sessions/2026_ch_0400000e.jsonl");
    write_expired(&unused);
    let [a, b] = ["a.jsonl", "b.jsonl"].map(|name| home.path.join(name));
    std::os::unix::fs::symlink(&a, &b).unwrap();
    std::os::unix::fs::symlink(&b, &a).unwrap();

    let _user = open_as_parent(&home, "sess-user", &a);
    home.advance("gc", 10_000);
    home.wait_timer("gc", 60_000);

    assert!(unused.exists());
}

/// At start no pi has had time to say what it has open: the claim on a file
/// that is not written yet waits for it, as the archive sweep does.
#[test]
fn a_claim_on_an_unwritten_file_survives_a_restart_until_the_first_tick() {
    let home = Home::new("link-restart");
    let mut daemon = home.start_daemon();
    home.wait_timer("gc", 10_000);
    let file = home.path.join("agents/sessions/2026_ch_0400000f.jsonl");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let user = open_as_parent(&home, "sess-user", &file);
    let claimed = claimed_set(&home);
    assert_eq!(claimed.len(), 1);
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    drop(user);

    let _restarted = home.start_daemon();
    home.wait_timer("gc", 10_000);
    assert_eq!(claimed_set(&home), claimed, "dropped at start");
    let mut cli = home.connect();
    cli.hello_cli();
    home.advance("gc", 10_000);
    home.wait_timer("gc", 60_000);

    let pruned = poll_until(Duration::from_secs(5), || {
        claimed_set(&home).is_empty().then_some(())
    });
    assert!(pruned.is_some(), "{:?}", claimed_set(&home));
}

/// What a sweep by name pattern must not reach, all long expired: a file
/// behind a linked directory, a directory named like a session file, and a
/// link to a file elsewhere. Returns what must survive.
fn strangers_in_the_archive(home: &Home) -> Vec<std::path::PathBuf> {
    let archive = home.path.join("agents/sessions");
    fs::create_dir_all(&archive).unwrap();
    let outside = home.path.join("unrelated");
    let behind = outside.join("ordinary.jsonl");
    write_expired(&behind);
    std::os::unix::fs::symlink("../../unrelated/", archive.join("alias")).unwrap();
    let dir = archive.join("dir/subdir.jsonl");
    let held = dir.join("unrelated.txt");
    write_expired(&held);
    fs::File::open(&dir)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(61 * 86_400))
        .unwrap();
    let elsewhere = home.path.join("elsewhere.jsonl");
    write_expired(&elsewhere);
    let link = archive.join("2026_ch_0500000a.jsonl");
    std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
    vec![behind, held, elsewhere, link]
}

#[test]
fn the_regular_archive_sweep_removes_only_the_archives_own_files() {
    let home = Home::new("sweep-own");
    let _daemon = home.start_daemon();
    let mut cli = home.connect();
    cli.hello_cli();
    home.wait_timer("gc", 10_000);
    let strangers = strangers_in_the_archive(&home);
    let unused = home.path.join("agents/sessions/2026_ch_0500000b.jsonl");
    write_expired(&unused);

    home.advance("gc", 10_000);
    home.wait_timer("gc", 60_000);

    assert!(!unused.exists(), "no sweep ran");
    for kept in strangers {
        assert!(fs::symlink_metadata(&kept).is_ok(), "{}", kept.display());
    }
}

#[test]
fn the_idle_archive_sweep_removes_only_the_archives_own_files() {
    let home = Home::new("sweep-own-idle");
    let mut daemon = home.start_daemon();
    home.wait_timer("gc", 10_000);
    let strangers = strangers_in_the_archive(&home);
    let unused = home.path.join("agents/sessions/2026_ch_0500000c.jsonl");
    write_expired(&unused);

    idle_exit_with_sweep(&home);
    let exit = wait_child(&mut daemon, Duration::from_secs(30));

    assert!(exit.is_some(), "no idle exit");
    assert!(!unused.exists(), "no sweep ran");
    for kept in strangers {
        assert!(fs::symlink_metadata(&kept).is_ok(), "{}", kept.display());
    }
}

/// The record may name the link and the user open what it leads to.
#[test]
fn a_parked_child_recorded_as_a_link_is_taken_over_through_its_file() {
    let home = Home::new("recorded-as-link");
    let _daemon = home.start_daemon();
    let mut parent = home.connect();
    parent.hello_ext("sess-parent");
    let id = "ch_0600000a";
    let real = home.path.join("renamed.jsonl");
    fs::write(&real, "{}\n").unwrap();
    std::os::unix::fs::symlink(&real, home.path.join(format!("{id}.jsonl"))).unwrap();
    spawn_fake(&home, &mut parent, id);
    parent.request_ok(json!({"type": "agent_park", "child_id": id}));

    let _claimer = open_as_parent(&home, "sess-claimer", &real);

    let record = record_of(&home, id);
    assert_eq!(record["parent_session"], "sess-claimer", "{record}");
    assert_eq!(record["driver"], "external", "{record}");
}
